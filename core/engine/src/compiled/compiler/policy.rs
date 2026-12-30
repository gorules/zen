use super::aliases::Aliases;
use super::{
    cache, Arc, Assign, Block, BlockId, Body, Case, Compiler, Condition, DecisionContent,
    DynamicLoader, EntityList, EvaluationError, Expr, Failure, Field, HashMap, Lookup, Member,
    Mode, Name, Op, Policy, Program, Read, Reference, Required, Scope, Slot, Step, Switch, Target,
};
use crate::policy::{
    blocks::{assertion::ConditionOperator, BlockKind, ConditionalReads},
    evaluator::EvalArtifact,
    queries::{dependency::WriteScope, scope::EntityForm},
    BlockRef, EvaluationError as Error, Severity, Workspace,
};
impl Program {
    pub(crate) async fn policy(
        loader: DynamicLoader,
        key: &str,
        content: Arc<DecisionContent>,
        goals: &[Name],
    ) -> Result<Self, Failure> {
        let recorder = Arc::new(cache::Recorder::new(loader));
        let source: DynamicLoader = recorder.clone();
        let documents =
            crate::policy::runtime::collect_transitive_policies(&source, key.into(), content)
                .await?;
        let mut workspace = Workspace::new();
        for (path, doc) in documents {
            workspace.set_policy_arc(path, doc);
        }
        let mut program = Self::from_workspace(&workspace, key, goals)?;
        program.links = recorder.links();
        Ok(program)
    }
    pub fn from_workspace(
        workspace: &Workspace,
        key: &str,
        goals: &[Name],
    ) -> Result<Self, Failure> {
        if workspace
            .evaluation_diagnostics(key)
            .iter()
            .any(|d| d.severity == Severity::Error)
        {
            return Err(Box::new(EvaluationError::Policy(
                Error::CompilationErrors {
                    policy_path: key.into(),
                },
            )));
        }
        let schema = workspace.eval_artifact(key);
        let graph = &schema.eval_graph;
        for goal in goals {
            if !graph.contains(goal) {
                return Err(Box::new(EvaluationError::Policy(Error::GoalNotFound(
                    goal.clone(),
                ))));
            }
        }
        let goals = if goals.is_empty() {
            graph.terminal_sinks(&schema.members)
        } else {
            goals.to_vec()
        };
        let program = Self::linked(schema.clone(), key, goals.clone(), false);
        let by_reference = || Self::linked(schema, key, goals, true);
        Ok(program
            .or_else(by_reference)
            .expect("records held by reference"))
    }
    fn linked(
        schema: Arc<EvalArtifact>,
        key: &str,
        goals: Vec<Name>,
        references: bool,
    ) -> Option<Self> {
        let graph = &schema.eval_graph;
        let mut compiler = Compiler::new(references);
        let mut sources: Vec<_> = schema.entity_sources.iter().collect();
        sources.sort_by_key(|(name, _)| *name);
        let items: Vec<_> = sources.iter().map(|_| compiler.slots.scope()).collect();
        let lists: Vec<_> = sources
            .iter()
            .zip(items)
            .map(|((name, s), item)| EntityList {
                path: s.path.clone(),
                source: compiler.slots.intern(&s.path),
                entity: compiler.slots.intern(name),
                entity_name: (*name).clone(),
                item,
                owner: s.owner.clone(),
            })
            .collect();
        schema.input_schema.place(&mut compiler.slots, &lists);
        let hydrated: Vec<_> = schema
            .reference_fields
            .iter()
            .map(|field| Reference {
                slot: compiler.slots.intern(&field.path),
                target: field.target.clone(),
                pool: compiler.slots.intern(&field.target),
                array: field.array,
            })
            .collect();
        let entity = EntityForm::new(&schema.entity_sources);
        let mut required = Vec::new();
        for path in graph.reachable_input_paths(&goals, &schema.members) {
            if entity
                .rewrite(&path)
                .is_some_and(|p| graph.written_at(&p, &schema.members))
            {
                continue;
            }
            let mut steps = |path: &str| {
                let optional = schema.data_model_paths.optional_steps(path);
                let mut slot = Slot::ROOT;
                path.split('.')
                    .enumerate()
                    .filter_map(|(i, k)| {
                        slot = compiler.slots.field(slot, k);
                        (!optional[i..].iter().any(|&o| o)).then_some(slot)
                    })
                    .collect::<Vec<_>>()
            };
            let direct = steps(&path);
            let fallback = path
                .split_once('.')
                .and_then(|(key, rest)| {
                    schema
                        .entity_sources
                        .get(key)
                        .map(|s| steps(&format!("{}.{rest}", s.path)))
                })
                .unwrap_or_else(|| direct.clone());
            required.push(Required {
                path,
                steps: direct,
                fallback,
            });
        }
        required.sort_by(|a, b| a.path.cmp(&b.path));
        let mut asked: Vec<(Slot, Vec<Slot>)> = vec![];
        for &slot in required
            .iter()
            .flat_map(|r| r.steps.iter().chain(&r.fallback))
        {
            let parent = compiler.slots[slot].parent;
            match asked.iter_mut().find(|(record, _)| *record == parent) {
                Some((_, fields)) if fields.contains(&slot) => {}
                Some((_, fields)) => fields.push(slot),
                None => asked.push((parent, vec![slot])),
            }
        }
        let mut demand = Demand {
            schema: &schema,
            ids: HashMap::default(),
            queue: vec![],
        };
        let roots: Vec<_> = goals
            .iter()
            .flat_map(|path| demand.read(path).writers)
            .collect();
        let mut blocks = Vec::new();
        while let Some(owner) = demand.queue.get(blocks.len()).cloned() {
            let rule = &schema.rule_by_ref[&owner];
            let plan = &schema.read_plans[&owner];
            let needs = plan.unconditional.iter();
            let needs = needs.map(|path| demand.read(path)).collect();
            let operands = schema
                .reads
                .get(&owner)
                .into_iter()
                .flat_map(|r| r.iter())
                .filter(|r| !r.via_alias && !r.unresolved)
                .map(|r| (r.path.clone(), compiler.slots.intern(&r.path)))
                .collect();
            let list = match rule.write_scope(&schema.classifier) {
                WriteScope::Entity(entity) => sources.iter().position(|(name, _)| **name == entity),
                _ => None,
            };
            let scope = Scope::new(Slot::ROOT);
            let before = compiler.effects;
            let mut op = match &rule.kind {
                BlockKind::Expression(e) => {
                    let mut assignments = vec![];
                    if !e.key.is_empty() && !e.value.is_empty() {
                        assignments.push(compiler.assignment(scope, scope.input, &e.key, &e.value));
                    }
                    Op::Assign(Assign {
                        list: assignments,
                        ..Default::default()
                    })
                }
                BlockKind::Assertion(a) => {
                    let conditions = a
                        .conditions
                        .iter()
                        .map(|c| Condition {
                            depth: c.depth,
                            and: c.operator == ConditionOperator::And,
                            expr: compiler.expression(scope, &c.expression),
                        })
                        .collect();
                    Op::Assert(compiler.target(scope.input, &a.output), conditions)
                }
                BlockKind::Match(m) => {
                    let ConditionalReads::Match(arms) = &plan.conditional else {
                        unreachable!("the plan of a match")
                    };
                    let cases = m
                        .arms
                        .iter()
                        .map(|arm| {
                            let mut values = m.arms.iter().zip(arms.iter());
                            let named = values.find(|(a, _)| a.id == arm.id);
                            let (first, plan) = named.expect("the arm itself");
                            let reads = plan.value_reads.iter();
                            let reads = reads.map(|path| demand.read(path)).collect();
                            Case {
                                tests: vec![(!arm.condition.is_empty())
                                    .then(|| compiler.expression(scope, &arm.condition))],
                                values: vec![(!first.value.is_empty())
                                    .then(|| compiler.expression(scope, &first.value))],
                                needs: vec![reads],
                                ..Default::default()
                            }
                        })
                        .collect();
                    Op::Switch(Switch {
                        outputs: vec![Field {
                            id: m.key.clone(),
                            target: compiler.target(scope.input, &m.key),
                            collect: false,
                        }],
                        mode: Mode::Match,
                        cases,
                        ..Default::default()
                    })
                }
                BlockKind::DecisionTable(table) => {
                    let outputs = table
                        .outputs
                        .iter()
                        .filter(|c| !c.field.is_empty())
                        .map(|c| Field {
                            id: c.id.clone(),
                            target: compiler.target(scope.input, &c.field),
                            collect: c.collect,
                        })
                        .collect();
                    let mut switch = compiler.table(
                        scope,
                        Mode::Fields,
                        &table.inputs,
                        outputs,
                        &table.rules,
                        || Some(Lookup::new(table.table_index()?, table.rules.len())),
                    );
                    for (row, case) in switch.cases.iter_mut().enumerate() {
                        case.needs = switch
                            .outputs
                            .iter()
                            .map(|out| {
                                let reads = plan.cell_reads(row as u32, &out.id);
                                reads.iter().map(|path| demand.read(path)).collect()
                            })
                            .collect();
                    }
                    Op::Switch(switch)
                }
            };
            let member = list.map(|id| compiler.member(id, &lists[id], &mut op));
            compiler.optimize(&mut op);
            if let Op::Switch(s) = &mut op {
                s.clash = Target::clash(s.outputs.iter().map(|o| &o.target));
                s.chained = s.clash || compiler.chained(s);
                s.share()
            }
            blocks.push(Block {
                effects: compiler.effects - before,
                writes: op.targets().iter().map(|t| t.slot).collect(),
                owner,
                op,
                needs,
                member,
                operands,
            });
        }
        let aliased = || Aliases::new(&blocks, &lists, &schema.reference_fields).written();
        if !references && (compiler.aliased() || aliased()) {
            return None;
        }
        let written: Vec<_> = (0..lists.len())
            .filter(|&i| {
                let mut members = blocks.iter().filter_map(|b| b.member.as_ref());
                members.any(|m| m.list == i)
            })
            .collect();
        for (i, list) in lists.iter().enumerate() {
            if !written.contains(&i) && compiler.slots.children(list.item).is_empty() {
                continue;
            }
            let fields = compiler.slots.fields(list.entity);
            compiler.slots.adopt(list.item, list.entity, &fields);
            compiler.widen(list.source, list.item);
        }
        let mut pools: Vec<_> = hydrated.iter().map(|r| r.target.clone()).collect();
        pools.sort();
        pools.dedup();
        let mut policy = Policy {
            entry: key.into(),
            schema,
            goals,
            required,
            asked,
            roots,
            ranks: vec![0; blocks.len()],
            blocks,
            courses: Default::default(),
            lists,
            written,
            pools,
            references: hydrated,
        };
        policy.arrange();
        Some(Self {
            body: Body::Policy(policy),
            expressions: compiler.code.len(),
            sites: compiler.sites,
            modules: 0,
            slots: compiler.slots,
            host: None,
            steps: false,
            links: Default::default(),
        })
    }
}

// Assign an address before descending, including for guarded cycles.
struct Demand<'a> {
    schema: &'a EvalArtifact,
    ids: HashMap<BlockRef, BlockId>,
    queue: Vec<BlockRef>,
}
impl Demand<'_> {
    fn read(&mut self, path: &Name) -> Read {
        let mut prefix = path.as_ref();
        let writers = loop {
            let owners = self.schema.eval_graph.demand_writers_for(prefix);
            if !owners.is_empty() {
                break owners
                    .iter()
                    .filter(|owner| self.schema.rule_by_ref.contains_key(*owner))
                    .map(|owner| {
                        *self.ids.entry(owner.clone()).or_insert_with(|| {
                            let id = BlockId(self.queue.len());
                            self.queue.push(owner.clone());
                            id
                        })
                    })
                    .collect();
            }
            let Some((short, _)) = prefix.rsplit_once('.') else {
                break Vec::new();
            };
            prefix = short;
        };
        Read {
            path: path.clone(),
            writers,
        }
    }
}

impl Switch {
    fn share(&mut self) {
        if self.chained || self.values().any(|e| e.draws()) {
            return;
        }
        let mut seen = HashMap::default();
        for (i, case) in self.cases.iter_mut().enumerate() {
            let cells = case.values.iter().zip(&self.outputs).enumerate();
            let first = |(j, (cell, field)): (usize, (&Option<Expr>, &Field))| match cell {
                Some(e) if e.records.is_none() && !field.collect => {
                    *seen.entry((j, e.id)).or_insert(i)
                }
                _ => i,
            };
            case.shares = cells.map(first).collect()
        }
    }
}
impl Op {
    fn targets(&mut self) -> Vec<&mut Target> {
        match self {
            Self::Assign(items) => items.list.iter_mut().map(|a| &mut a.target).collect(),
            Self::Assert(target, _) => vec![target],
            Self::Switch(s) => s.outputs.iter_mut().map(|o| &mut o.target).collect(),
            _ => vec![],
        }
    }
}
impl Compiler {
    fn rebase(&mut self, target: Slot, root: Slot, slot: Slot) -> Slot {
        if slot == root {
            return target;
        }
        let parent = self.slots[slot].parent;
        let parent = self.rebase(target, root, parent);
        match self.slots[slot].step.clone() {
            Step::Field(key) => self.slots.field(parent, &key),
            Step::Index(i) => self.slots.element(parent, i),
            Step::Scope => unreachable!(),
        }
    }
    fn member(&mut self, id: usize, list: &EntityList, op: &mut Op) -> Member {
        if self.slots.references {
            return Member {
                list: id,
                parents: vec![],
                owners: vec![],
                lifts: vec![],
            };
        }
        let owner = list.owner.as_ref().map(|name| {
            let parent = self.slots[list.source].parent;
            (self.slots.field(list.entity, name), parent)
        });
        let mut lifts = vec![];
        for target in op.targets() {
            let field = target.slot;
            let item = self.rebase(list.item, list.entity, field);
            match owner.filter(|(view, _)| self.slots.ancestors(field).any(|s| s == *view)) {
                Some((view, parent)) => lifts.push((field, item, self.rebase(parent, view, field))),
                None => target.slot = item,
            }
        }
        let reads: Vec<_> = (op.expressions()).flat_map(|e| e.reads()).collect();
        let mut parents = vec![];
        let mut owners = vec![];
        for slot in reads {
            let path: Vec<_> = std::iter::once(slot)
                .chain(self.slots.ancestors(slot))
                .collect();
            if path.last() != Some(&Slot::ROOT) {
                continue;
            }
            if !path.contains(&list.entity) && !parents.contains(&slot) {
                parents.push(slot)
            }
            let Some((view, parent)) = owner else {
                continue;
            };
            let read = if path.contains(&view) {
                slot
            } else if slot == list.entity || slot == Slot::ROOT {
                view
            } else {
                continue;
            };
            let item = self.rebase(list.item, list.entity, read);
            let source = self.rebase(parent, view, read);
            owners.push((read, item, source));
        }
        Member {
            list: id,
            parents,
            owners,
            lifts,
        }
    }
}
