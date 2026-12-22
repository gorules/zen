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
        let documents =
            crate::policy::runtime::collect_transitive_policies(&loader, key.into(), content)
                .await?;
        let mut workspace = Workspace::new();
        for (path, doc) in documents {
            workspace.set_policy_arc(path, doc);
        }
        Self::from_workspace(&workspace, key, goals)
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
            let mut member = match rule.write_scope(&schema.classifier) {
                WriteScope::Entity(entity) => {
                    schema.entity_sources.get(entity.as_ref()).map(|s| Member {
                        parents: None,
                        path: s.path.clone(),
                        source: compiler.slots.intern(&s.path),
                        entity: compiler.slots.intern(&entity),
                        owner: s
                            .owner
                            .as_ref()
                            .zip(s.path.rsplit_once('.'))
                            .map(|(k, (p, _))| (k.clone(), compiler.slots.intern(p))),
                    })
                }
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
                    Op::Assign(assignments)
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
                                duplicates: 0,
                                keyed: false,
                                tests: vec![(!arm.condition.is_empty())
                                    .then(|| compiler.expression(scope, &arm.condition))],
                                values: vec![(!arm.value.is_empty())
                                    .then(|| compiler.expression(scope, &arm.value))],
                                needs: vec![reads],
                            }
                        })
                        .collect();
                    Op::Switch(Switch {
                        mode: Mode::Match,
                        reference: None,
                        predicates: 0,
                        inputs: vec![],
                        outputs: vec![Field {
                            id: m.key.clone(),
                            target: compiler.target(scope.input, &m.key),
                            collect: false,
                        }],
                        cases,
                        dispatch: None,
                        group_values: false,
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
            compiler.optimize(&mut op);
            // After demand, a scalar match/table has at most one selected
            // writer per row. No row can observe a sibling's publication.
            if let Op::Switch(s) = &mut op {
                if s.outputs.len() == 1
                    && !s.outputs[0].collect
                    && !s.dispatch.as_ref().is_some_and(|d| d.direct.is_some())
                    && s.cases
                        .iter()
                        .flat_map(|c| c.values.iter().flatten())
                        .all(|v| !v.ordered)
                {
                    let mut seen = ahash::HashSet::default();
                    for v in s
                        .cases
                        .iter_mut()
                        .flat_map(|c| c.values.iter_mut().flatten())
                    {
                        v.binding = compiler.binding(v);
                        if let Some(key) = v.binding {
                            s.group_values |= !seen.insert(key)
                        }
                    }
                }
            }
            if let Some(m) = &mut member {
                m.parents = compiler.member_inputs(m, &op);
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
        // A whole-list alias must observe later item mutations. Keep the
        // existing identity-preserving path for that entire collection.
        let mut sources = ahash::HashSet::default();
        for m in blocks.iter().filter_map(|b| b.member.as_ref()) {
            sources.insert(m.source);
        }
        for source in sources {
            if compiler.isolate
                || !schema.reference_fields.is_empty()
                || blocks.iter().any(|b| compiler.escapes(source, b))
            {
                for m in blocks
                    .iter_mut()
                    .filter_map(|b| b.member.as_mut())
                    .filter(|m| m.source == source)
                {
                    m.parents = None
                }
            }
        }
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
        let mut seen = ahash::HashSet::default();
        let windows = compiler.windows(
            span,
            roots
                .iter()
                .map(|id| {
                    let b = &blocks[id.0];
                    if !seen.insert(id.0)
                        || b.member.is_some()
                        || b.needs.iter().any(|r| !r.writers.is_empty())
                    {
                        return None;
                    }
                    b.op.assignments()
                })
                .collect(),
        );
        let body = Body::Policy(Policy {
            windows,
            span,
            entry: key.into(),
            schema,
            goals,
            required,
            roots,
            members: blocks
                .iter()
                .any(|b| b.member.as_ref().is_some_and(|m| m.parents.is_none())),
            blocks,
        });
        Ok(Self {
            runtime: RuntimeOptions::default(),
            body,
            code: compiler.code,
            sites: compiler.sites,
            modules: 0,
            slots: compiler.slots,
            isolate: compiler.isolate,
            host: None,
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

impl Op {
    fn operands(&self, mut visit: impl FnMut(&Expr) -> bool) -> bool {
        match self {
            Self::Assign(items) => items.iter().all(|a| visit(&a.source)),
            Self::Assert(_, items) => items.iter().all(|a| visit(&a.expr)),
            Self::Switch(s) => s
                .inputs
                .iter()
                .filter_map(|i| i.source.as_ref())
                .chain(
                    s.cases
                        .iter()
                        .flat_map(|c| c.tests.iter().chain(&c.values).flatten()),
                )
                .all(visit),
            _ => false,
        }
    }
}
impl Compiler {
    fn overlaps(&self, a: Slot, b: Slot) -> bool {
        a == b || self.slots.ancestors(a).any(|s| s == b) || self.slots.ancestors(b).any(|s| s == a)
    }
    fn member_inputs(&self, m: &Member, op: &Op) -> Option<Vec<Slot>> {
        let mut parents = Vec::new();
        let valid=op.operands(|e|{
            let (Ok(map),Ok(code))=(&e.linked,&self.code[e.id.0]) else{return false};
            if code.ordered_with_frozen_time() || code.local_stores(){return false}
            code.reads().all(|d|{
                let lane::Access::Read(local)=d.access else{return false};
                let s=map[local];
                if s==Slot::ROOT || s==m.entity || self.overlaps(s,m.source){return false}
                let mut root=s;
                while !matches!(self.slots[root].step,Step::Scope){
                    if self.slots[root].parent==m.entity{
                        return !matches!((&m.owner,&self.slots[root].step),(Some((name,_)),Step::Field(key)) if name.as_ref()==key.as_str())
                    }
                    root=self.slots[root].parent
                }
                if root==Slot::ROOT && !parents.contains(&s){parents.push(s)}
                true
            })
        });
        valid.then_some(parents)
    }
    fn escapes(&self, source: Slot, b: &Block) -> bool {
        if let Some(m) = &b.member {
            if m.source == source {
                return m.parents.is_none();
            }
            if self.overlaps(m.source, source) {
                return true;
            }
        }
        let replaces = |target: &Target| self.overlaps(target.slot, source);
        let written = match &b.op {
            Op::Assign(items) => items.iter().any(|a| replaces(&a.target)),
            Op::Assert(t, _) => replaces(t),
            Op::Switch(s) => s.outputs.iter().any(|o| replaces(&o.target)),
            _ => true,
        };
        written
            || !b.op.operands(|e| {
                let (Ok(map), Ok(code)) = (&e.linked, &self.code[e.id.0]) else {
                    return false;
                };
                code.is_reduction()
                || code.reads().all(
                    |d| matches!(d.access,lane::Access::Read(s) if !self.overlaps(map[s],source)),
                )
            })
    }
}
