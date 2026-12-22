use super::*;
use crate::policy::{
    blocks::{assertion::ConditionOperator, BlockKind},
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
        let mut compiler = Compiler::default();
        let mut sources: Vec<_> = schema.entity_sources.iter().collect();
        sources.sort_by_key(|(name, _)| *name);
        let items: Vec<_> = sources.iter().map(|_| compiler.slots.scope()).collect();
        let tables: Vec<_> = sources
            .iter()
            .zip(items)
            .map(|((name, s), item)| Table {
                path: s.path.clone(),
                source: compiler.slots.intern(&s.path),
                entity: compiler.slots.intern(name),
                item,
                owner: s.owner.clone(),
            })
            .collect();
        let references: Vec<_> = schema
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
            let plan = schema.read_plans.get(&owner);
            let needs = plan
                .into_iter()
                .flat_map(|p| p.unconditional.iter())
                .map(|path| demand.read(path))
                .collect();
            let operands = schema
                .reads
                .get(&owner)
                .into_iter()
                .flat_map(|r| r.iter())
                .filter(|r| !r.via_alias && !r.unresolved)
                .map(|r| (r.path.clone(), compiler.slots.intern(&r.path)))
                .collect();
            let table = match rule.write_scope(&schema.classifier) {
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
                    let cases = m
                        .arms
                        .iter()
                        .map(|arm| {
                            let reads = plan
                                .and_then(|p| p.match_arm_reads(&arm.id))
                                .unwrap_or_default()
                                .iter()
                                .map(|path| demand.read(path))
                                .collect();
                            Case {
                                tests: vec![(!arm.condition.is_empty())
                                    .then(|| compiler.expression(scope, &arm.condition))],
                                values: vec![(!arm.value.is_empty())
                                    .then(|| compiler.expression(scope, &arm.value))],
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
                            exclusive: false,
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
                            exclusive: false,
                        })
                        .collect();
                    let mut switch =
                        compiler.table(scope, Mode::Fields, &table.inputs, outputs, &table.rules);
                    for (row, case) in switch.cases.iter_mut().enumerate() {
                        case.needs = switch
                            .outputs
                            .iter()
                            .map(|out| {
                                plan.into_iter()
                                    .flat_map(|p| p.cell_reads(row as u32, &out.id))
                                    .map(|p| demand.read(&p))
                                    .collect()
                            })
                            .collect();
                    }
                    Op::Switch(switch)
                }
            };
            let member = table.map(|id| compiler.member(id, &tables[id], &mut op));
            compiler.optimize(&mut op);
            if let Op::Switch(s) = &mut op {
                s.share();
            }
            blocks.push(Block {
                effects: compiler.effects - before,
                owner,
                op,
                needs,
                member,
                operands,
            });
        }
        let written: Vec<_> = (0..tables.len())
            .filter(|&i| {
                let mut members = blocks.iter().filter_map(|b| b.member.as_ref());
                members.any(|m| m.table == i)
            })
            .collect();
        for table in written.iter().map(|&i| &tables[i]) {
            let mut scopes = vec![(table.entity, compiler.slots.fields(table.entity))];
            for block in &blocks {
                block.op.operands(|e| {
                    let (Ok(map), Ok(code)) = (&e.linked, &compiler.code[e.id.0]) else {
                        return;
                    };
                    let mut reads = code.reads().filter_map(|d| match d.access {
                        lane::Access::Read(s) => Some(map[s]),
                        _ => None,
                    });
                    if reads.any(|s| s == table.source) {
                        scopes.extend(
                            (code.slots().iter().skip(1))
                                .filter(|(_, path)| matches!(path.step, Step::Scope))
                                .map(|(scope, _)| (scope, code.slots().fields(scope))),
                        )
                    }
                });
            }
            for (scope, fields) in scopes {
                compiler.slots.adopt(table.item, scope, &fields)
            }
        }
        let mut pools: Vec<_> = references.iter().map(|r| r.target.clone()).collect();
        pools.sort();
        pools.dedup();
        // Guarded writers count even if only a subset of rows will need
        // them. Keep the visited mask across phases so each runs once.
        let span = if compiler.effects == 0 {
            Span::default()
        } else {
            let mut seen = vec![false; blocks.len()];
            Span::plan(roots.iter().map(|&root| {
                let mut pending = vec![root];
                let mut count = 0;
                seen.fill(false);
                while let Some(id) = pending.pop() {
                    if std::mem::replace(&mut seen[id.0], true) {
                        continue;
                    }
                    let b = &blocks[id.0];
                    count += b.effects;
                    pending.extend(b.needs.iter().flat_map(|read| &read.writers));
                    if let Op::Switch(s) = &b.op {
                        pending.extend(
                            s.cases
                                .iter()
                                .flat_map(|case| case.needs.iter().flatten())
                                .flat_map(|read| &read.writers),
                        );
                    }
                }
                (count, true)
            }))
        };
        compiler
            .code
            .iter_mut()
            .flatten()
            .for_each(lane::Program::detach);
        let body = Body::Policy(Policy {
            span,
            entry: key.into(),
            schema,
            goals,
            required,
            roots,
            blocks,
            tables,
            written,
            pools,
            references,
        });
        Ok(Self {
            runtime: RuntimeOptions::default(),
            body,
            code: compiler.code,
            sites: compiler.sites,
            modules: 0,
            slots: compiler.slots,
            isolate: false,
            host: None,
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
        let [field] = self.outputs.as_slice() else {
            return;
        };
        let values = || self.cases.iter().flat_map(|c| &c.values).flatten();
        if field.collect || values().any(|v| v.ordered) {
            return;
        }
        let mut seen = HashMap::default();
        for (i, case) in self.cases.iter_mut().enumerate() {
            case.shares = case
                .values
                .iter()
                .flatten()
                .find(|v| v.records.is_none())
                .map(|v| *seen.entry(v.id).or_insert(i));
        }
    }
}
impl Op {
    fn operands(&self, visit: impl FnMut(&Expr)) {
        match self {
            Self::Assign(items) => items.iter().map(|a| &a.source).for_each(visit),
            Self::Assert(_, items) => items.iter().map(|a| &a.expr).for_each(visit),
            Self::Switch(s) => (s.inputs.iter().filter_map(|i| i.source.as_ref()))
                .chain(
                    s.cases
                        .iter()
                        .flat_map(|c| c.tests.iter().chain(&c.values).flatten()),
                )
                .for_each(visit),
            _ => {}
        }
    }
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
    fn member(&mut self, id: usize, table: &Table, op: &mut Op) -> Member {
        let mut writes = vec![];
        for target in op.targets() {
            target.slot = self.rebase(table.item, table.entity, target.slot);
            self.slots.collection(target.slot, std::iter::empty());
            writes.push(target.slot);
        }
        let mut reads = vec![];
        op.operands(|e| {
            if let (Ok(map), Ok(code)) = (&e.linked, &self.code[e.id.0]) {
                reads.extend(code.reads().filter_map(|d| match d.access {
                    lane::Access::Read(s) => Some(map[s]),
                    _ => None,
                }))
            }
        });
        let owner = table.owner.as_ref().map(|name| {
            let parent = self.slots[table.source].parent;
            (self.slots.field(table.entity, name), parent)
        });
        let mut parents = vec![];
        let mut owners = vec![];
        for slot in reads {
            let path: Vec<_> = std::iter::once(slot)
                .chain(self.slots.ancestors(slot))
                .collect();
            if path.last() != Some(&Slot::ROOT) {
                continue;
            }
            if !path.contains(&table.entity) && !parents.contains(&slot) {
                parents.push(slot)
            }
            let Some((view, parent)) = owner else {
                continue;
            };
            let read = if path.contains(&view) {
                slot
            } else if slot == table.entity || slot == Slot::ROOT {
                view
            } else {
                continue;
            };
            let item = self.rebase(table.item, table.entity, read);
            let source = self.rebase(parent, view, read);
            owners.push((read, item, source));
        }
        Member {
            table: id,
            parents,
            owners,
            writes,
        }
    }
}
