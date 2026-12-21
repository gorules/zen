//! Resolve all imports and reads while compiling. Conditional and shared
//! writers track visitation per request. A private, unconditional chain
//! runs in dependency order in the same body as its only consumer.
use super::artifact::{Artifact, Iteration};
use super::{BlockSite, PolicyPlan};
use crate::compiled::census::Census;
use crate::compiled::pinning::Located;
use crate::compiled::runtime::lookup::{Cell, Lookup, Mode, Rule};
use crate::compiled::runtime::{
    Assertion, Body, Choice, Compute, Condition, Id, Key, Map, Need, Observation, Op, Program,
    Reduce, Site, Slot, Step, Test, Write,
};
use crate::policy::blocks::{
    AssertionIr, Block, BlockKind, ConditionOperator, ConditionalReads, DecisionTableIr, ROW_ID_KEY,
};
use ahash::{HashMap, HashSet};
use std::collections::BTreeMap;
use std::sync::Arc;
use zen_expression::lane::LaneProgram;
use zen_expression::vm::VMError;
use zen_expression::ExpressionKind::{self, Standard, Unary};
use zen_expression::IsolateError;

// Indices in the sorted artifact include unreachable and statically
// inlined writers. Only demanded writers get a separate function ID.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct WriterIndex(usize);

struct Writer {
    direct: Vec<WriterIndex>,
    needs: Vec<Need<WriterIndex>>,
    step: Step,
}

impl PolicyPlan {
    pub(crate) fn compile(artifact: &Artifact, goals: Arc<[Key]>) -> Self {
        let inputs = super::requirements::Requirements::link(artifact, goals);
        let mut visible: Vec<_> = artifact.rules().collect();
        visible.sort_unstable_by(|(a, _), (b, _)| {
            (&a.policy_path, &a.block_id).cmp(&(&b.policy_path, &b.block_id))
        });
        let ids: HashMap<_, _> = visible
            .iter()
            .enumerate()
            .map(|(i, (owner, _))| ((*owner).clone(), WriterIndex(i)))
            .collect();
        let resolve = |key: &str| -> Vec<WriterIndex> {
            artifact
                .writers_of_longest_prefix(key)
                .iter()
                .filter_map(|owner| ids.get(owner).copied())
                .collect()
        };
        let roots: Vec<_> = inputs
            .roots()
            .iter()
            .flat_map(|path| resolve(path))
            .collect();
        let mut sites = Vec::new();
        let mut writers: Vec<Option<Writer>> = (0..visible.len()).map(|_| None).collect();
        let mut mutable = HashSet::default();
        let mut pending = roots.clone();
        while let Some(id) = pending.pop() {
            if writers[id.0].is_some() {
                continue;
            }
            let (owner, rule) = visible[id.0];
            let mut site = BlockSite {
                owner: owner.clone(),
                projection: Default::default(),
                iteration: artifact.iteration(rule),
                expressions: Vec::new(),
                invalid: Vec::new(),
            };
            let mut step = Step::new(Slot::INPUT, Slot::INPUT, site.lower(rule));
            let mut operands: Vec<_> = artifact
                .reads
                .get(owner)
                .into_iter()
                .flat_map(|reads| reads.iter())
                .filter(|read| !read.via_alias && !read.unresolved)
                .map(|read| read.path.clone())
                .collect();
            operands.sort_unstable();
            operands.dedup();
            step.observation = Observation::Project(Site(sites.len()), operands.into());
            if !matches!(step.action.op, Op::Copy) {
                step.action.publish.mode = Write::Assign;
            }
            let mut direct = Vec::new();
            let mut needs = Vec::new();
            if let Some(plan) = artifact.read_plans.get(owner) {
                direct.extend(plan.unconditional.iter().flat_map(|key| resolve(key)));
                // For a single receiver, output reads are demanded in selected
                // cell order. Siblings share a sorted union before any commits.
                let mut union = BTreeMap::<Key, Vec<Condition>>::new();
                let mut require = |key: &Key, condition: Condition| {
                    if site.iteration.is_some() {
                        union.entry(key.clone()).or_default().push(condition);
                    } else {
                        needs.push(Need {
                            any: vec![condition],
                            targets: resolve(key),
                        });
                    }
                };
                match (&plan.conditional, &rule.kind) {
                    (ConditionalReads::Match(arms), _) => {
                        let mut first = HashMap::default();
                        for (arm, reads) in arms.iter().enumerate() {
                            let source = *first.entry(&reads.arm_id).or_insert(arm);
                            for key in arms[source].value_reads.iter() {
                                require(key, Condition::Hit(arm));
                            }
                        }
                    }
                    (ConditionalReads::DecisionTable(cells), BlockKind::DecisionTable(ir)) => {
                        for cell in cells.iter() {
                            if let Some(col) = ir.outputs.iter().position(|o| o.id == cell.col_id) {
                                for key in cell.cell_reads.iter() {
                                    require(key, Condition::Cell(cell.row_idx as usize, col));
                                }
                            }
                        }
                    }
                    _ => {}
                }
                for (key, any) in union {
                    needs.push(Need {
                        any,
                        targets: resolve(&key),
                    });
                }
                needs.retain_mut(|need| {
                    need.targets
                        .retain(|&target| target != id && !direct.contains(&target));
                    !need.targets.is_empty()
                });
                if site.iteration.is_none() && matches!(rule.kind, BlockKind::Match(_)) {
                    // Only one arm can win for a given row. Different arms with
                    // the same ordered dependencies share a single selection.
                    let mut arms = Vec::<Need<WriterIndex>>::new();
                    for need in std::mem::take(&mut needs) {
                        if let Some(prior) = arms.last_mut().filter(|prev| prev.any == need.any) {
                            prior.targets.extend(need.targets);
                        } else {
                            arms.push(need);
                        }
                    }
                    for arm in arms {
                        if let Some(prior) = needs.iter_mut().find(|p| p.targets == arm.targets) {
                            prior.any.extend(arm.any);
                        } else {
                            needs.push(arm);
                        }
                    }
                }
            }
            pending.extend(direct.iter().copied());
            for need in &needs {
                pending.extend(need.targets.iter().copied());
            }
            for key in destinations(rule) {
                ancestors(&mut mutable, key);
            }
            if let Some((_, path, _)) = &site.iteration {
                mutable.insert(path.clone());
                ancestors(&mut mutable, path);
            }
            sites.push(site);
            writers[id.0] = Some(Writer {
                direct,
                needs,
                step,
            });
        }
        let mut derived_dates = Vec::new();
        for writer in writers.iter().flatten() {
            if sites[writer.step.observation.site().unwrap().0]
                .iteration
                .is_some()
            {
                continue;
            }
            if artifact.input_schema.has_dates() {
                if let Op::Compute(compute) = &writer.step.action.op {
                    if let Some((root, _)) = compute.outputs[0].split_once('.') {
                        if artifact.input_schema.root(root)
                            && compute.program.reads().any(|input| {
                                zen_types::path::DotPath::under(input, root)
                                    && artifact.input_schema.date_property(input)
                            })
                            && !derived_dates.iter().any(|name: &Key| name.as_ref() == root)
                        {
                            derived_dates.push(Key::from(root));
                        }
                    }
                }
            }
        }
        for writer in writers.iter_mut().flatten() {
            let site = &sites[writer.step.observation.site().unwrap().0];
            let rule = &artifact.rule_by_ref[&site.owner];
            bindings(writer, &site.iteration, &mutable, rule, artifact);
        }
        order_member_reads(&mut writers, &sites, artifact);
        let program = link(roots, writers);
        Self {
            references: super::references::Plan::link(artifact, &inputs, &program),
            program,
            inputs,
            layout: Default::default(),
            sites,
            derived_dates,
        }
    }
}

fn link(roots: Vec<WriterIndex>, mut writers: Vec<Option<Writer>>) -> Program {
    let mut dynamic: Vec<_> = writers
        .iter()
        .flatten()
        .flat_map(|w| &w.needs)
        .flat_map(|need| need.targets.iter().copied())
        .collect();
    let mut body = vec![Id::ROOT; writers.len()];
    let mut code = vec![Body::default()];
    let mut seen = vec![false; writers.len()];
    if !dynamic.is_empty() {
        // A single direct predecessor sees exactly its consumer's first
        // visits. Keep a separate entry if any other route can reach it,
        // even from another goal or a conditional arm in the same policy.
        let mut separate = vec![false; writers.len()];
        for id in roots.iter().chain(&dynamic) {
            separate[id.0] = true;
        }
        for writer in writers.iter_mut().flatten() {
            // Several fields of one table can name the same writer.
            writer.direct.dedup();
            for id in &writer.direct {
                separate[id.0] |= writer.direct.len() != 1 || seen[id.0];
                seen[id.0] = true;
            }
        }
        seen.fill(false);
        let mut private = 0;
        while let Some(id) = dynamic.pop() {
            if body[id.0] != Id::ROOT {
                continue;
            }
            if separate[id.0] {
                body[id.0] = Id(code.len());
                code.push(Body::default());
            } else {
                private += 1;
            }
            dynamic.extend(writers[id.0].as_ref().unwrap().direct.iter().copied());
        }
        if private != 0 {
            Census::domain("policy private predecessors", private, 0);
        }
    }
    for writer in writers.iter_mut().flatten() {
        writer.step.action.needs = std::mem::take(&mut writer.needs)
            .into_iter()
            .map(|need| Need {
                any: need.any,
                targets: need.targets.into_iter().map(|i| body[i.0]).collect(),
            })
            .collect();
    }
    let mut stack: Vec<_> = roots.into_iter().rev().map(|i| (i, false)).collect();
    while let Some((id, emit)) = stack.pop() {
        if emit {
            code[Id::ROOT.0]
                .steps
                .push(writers[id.0].take().unwrap().step);
        } else if !std::mem::replace(&mut seen[id.0], true) {
            if body[id.0] != Id::ROOT {
                code[Id::ROOT.0].steps.push(Step::new(
                    Slot::INPUT,
                    Slot::INPUT,
                    Op::Demand(vec![body[id.0]]),
                ));
            } else {
                stack.push((id, true));
                let deps = &writers[id.0].as_ref().unwrap().direct;
                stack.extend(deps.iter().rev().map(|&i| (i, false)));
            }
        }
    }
    for (mut id, &entry) in body.iter().enumerate() {
        if entry == Id::ROOT {
            continue;
        }
        let steps = &mut code[entry.0].steps;
        // Follow the private prefix iteratively. Each original step keeps
        // its own observation, gate, member domain and failure site.
        loop {
            let writer = writers[id].take().expect("unique writer entry");
            steps.push(writer.step);
            if let [next] = writer.direct.as_slice() {
                if body[next.0] == Id::ROOT {
                    id = next.0;
                    continue;
                }
            }
            if !writer.direct.is_empty() {
                let targets = writer.direct.into_iter().map(|i| body[i.0]).collect();
                steps.push(Step::new(Slot::INPUT, Slot::INPUT, Op::Demand(targets)));
            }
            break;
        }
        steps.reverse();
    }
    Program::link(code)
}

fn destinations(block: &Block) -> Vec<&Key> {
    match &block.kind {
        BlockKind::Expression(ir) => vec![&ir.key],
        BlockKind::Assertion(ir) => vec![&ir.output],
        BlockKind::Match(ir) => vec![&ir.key],
        BlockKind::DecisionTable(ir) => ir.outputs.iter().map(|o| &o.field).collect(),
    }
}

fn ancestors(mutable: &mut HashSet<Key>, path: &str) {
    for (i, _) in path.match_indices('.') {
        mutable.insert(Key::from(&path[..i]));
    }
}

// The second component marks expression values that can escape to a destination.
// A whole-object read that escapes into an assignment must share the same
// receiver as a later descendant write. Pure field projections and segmented
// reductions are safe to keep as typed, independently borrowed columns.
fn bindings(
    writer: &mut Writer,
    iteration: &Option<Iteration>,
    mutable: &HashSet<Key>,
    rule: &Block,
    artifact: &Artifact,
) {
    let step = &mut writer.step;
    let outputs = destinations(rule);
    let alias = outputs.iter().any(|key| mutable.contains(*key));
    let mut expose = Vec::<Key>::new();
    let mut ordered = false;
    step.action.op.expressions(|program, escapes| {
        // The policy dependency graph can retain a qualified '$root.x'
        // spelling. Only narrow an escaping receiver when it also names
        // the same physical field in the resolved dependency set.
        if escapes && program.root()
            && !(program.record_fields_only()
                && matches!(&step.observation, Observation::Project(_, keys)
                    if program.reads().all(|key| keys.binary_search_by(|k| k.as_ref().cmp(key)).is_ok())))
        {
            ordered = true;
            expose.push(Key::from(""));
        }
        for (key, exposed) in program.exposures(alias) {
            if let Some((entity, path, owner)) = iteration {
                let synthetic = owner.as_ref().is_some_and(|name| {
                    key.strip_prefix(entity.as_ref())
                        .and_then(|s| s.strip_prefix('.'))
                        .is_some_and(|tail| {
                            tail == name.as_ref()
                                || tail
                                    .strip_prefix(name.as_ref())
                                    .and_then(|s| s.strip_prefix('.'))
                                    .is_some_and(|p| p.split('.').next() == path.rsplit('.').next())
                        })
                });
                // The linker checks direct collection reads against all
                // the writer's item destinations, including table cells.
                ordered |= synthetic || key == entity.as_ref();
            }
            if escapes
                && (mutable.contains(key) || alias)
                && exposed
                && !expose.iter().any(|path| path.as_ref() == key)
            {
                expose.push(Key::from(key));
            }
        }
    });
    step.shared = expose;
    if let Some((name, path, owner)) = iteration {
        // A write below the synthetic owner updates the actual parent.
        // Resolve the parent receiver once so later siblings see the write.
        if let Some(owner) = owner {
            let binding = format!("{name}.{owner}");
            ordered |= outputs
                .iter()
                .any(|key| zen_types::path::DotPath::under(key, &binding));
        }
        // Keep a live receiver when a selected value can first demand
        // another writer for this member, or when it exposes a nested item.
        if !writer.needs.is_empty()
            || step
                .shared
                .iter()
                .any(|key| zen_types::path::DotPath::under(key, name))
        {
            step.shared.push(path.clone());
        }
        // The same referenced object can occupy multiple positions.
        ordered |= artifact.reference_fields.iter().any(|f| f.path == *path);
        step.action.map = Some(Map {
            name: Some(name.clone()),
            path: path.clone(),
            owner: owner.as_ref().and_then(|field| {
                path.rsplit_once('.')
                    .map(|(parent, _)| (field.clone(), Key::from(parent)))
            }),
            singleton: true,
        });
        step.ordered = ordered;
    }
}

// A filtered list can retain the same receivers as its input. When a map
// observes that list, each sibling sees the preceding commits through it.
// Follow escaped collection values through singleton assignments, including
// imports and conditional results. A reduction that only reads item fields
// cannot publish an alias of its input items.
fn order_member_reads(writers: &mut [Option<Writer>], sites: &[BlockSite], artifact: &Artifact) {
    let mut aliases = HashMap::<Key, HashSet<Key>>::default();
    for writer in writers.iter().flatten().filter(|w| !w.step.ordered) {
        if let Some(map) = &writer.step.action.map {
            aliases.entry(map.path.clone()).or_default();
        }
    }
    if aliases.is_empty() {
        return;
    }
    let mut links = HashMap::<Key, HashSet<Key>>::default();
    for writer in writers
        .iter()
        .flatten()
        .filter(|w| w.step.action.map.is_none())
    {
        let site = &sites[writer.step.observation.site().unwrap().0];
        let outputs = destinations(&artifact.rule_by_ref[&site.owner]);
        writer.step.action.op.expressions(|program, escapes| {
            if !escapes {
                return;
            }
            for key in program.escaping_inputs() {
                links
                    .entry(Key::from(key))
                    .or_default()
                    .extend(outputs.iter().copied().cloned());
            }
        });
    }
    for (path, names) in &mut aliases {
        let mut pending = vec![path.clone()];
        while let Some(key) = pending.pop() {
            let parents = key.match_indices('.').map(|(i, _)| &key[..i]);
            for source in std::iter::once(key.as_ref()).chain(parents) {
                for target in links.get(source).into_iter().flatten() {
                    if names.insert(target.clone()) {
                        pending.push(target.clone());
                    }
                }
            }
        }
    }
    for writer in writers.iter_mut().flatten().filter(|w| !w.step.ordered) {
        let Some(map) = &writer.step.action.map else {
            continue;
        };
        let names = &aliases[&map.path];
        if !names.is_empty() {
            writer.step.action.op.expressions(|program, _| {
                writer.step.ordered |= program.reads().any(|key| {
                    names
                        .iter()
                        .any(|alias| zen_types::path::DotPath::overlaps(key, alias))
                });
            });
        }
    }
}

impl BlockSite {
    fn invalid(&mut self, stage: usize, error: IsolateError) -> Key {
        let text = error.to_string().into();
        self.invalid.push((stage, error));
        text
    }

    fn lower(&mut self, rule: &Block) -> Op {
        let id = &rule.id;
        match &rule.kind {
            BlockKind::Expression(ir) => {
                if ir.key.is_empty() || ir.value.is_empty() {
                    return Op::Copy;
                }
                self.expressions.push(ir.value.clone());
                match LaneProgram::located(&ir.value, Standard, Located::block(id)) {
                    Ok(program) => Op::Compute(Compute {
                        program: program.into(),
                        outputs: vec![ir.key.clone()],
                    }),
                    Err(err) => Op::Fail(self.invalid(0, err)),
                }
            }
            BlockKind::Assertion(ir) => {
                let mut tests = Vec::new();
                for condition in &ir.conditions {
                    let source = &condition.expression;
                    let label = Located::condition(id, &condition.id);
                    let stage = tests.len();
                    tests.push(
                        LaneProgram::located(source, Standard, label)
                            .map(Into::into)
                            .map_err(|err| self.invalid(stage, err)),
                    );
                    self.expressions.push(source.clone());
                }
                Op::Assert(Assertion {
                    tests,
                    output: ir.output.clone(),
                    reduce: reduce(ir),
                })
            }
            BlockKind::Match(ir) => {
                let mut tests = Vec::new();
                let mut values = Vec::new();
                let mut invalid_values = Vec::new();
                for arm in &ir.arms {
                    self.expressions.push(arm.condition.clone());
                    let label = Located::arm(id, &arm.id);
                    tests.push(if arm.condition.is_empty() {
                        Test::Always
                    } else {
                        match LaneProgram::located(&arm.condition, Standard, label) {
                            Ok(program) => Test::Expr(program.into()),
                            Err(err) => Test::Invalid(self.invalid(tests.len(), err)),
                        }
                    });
                }
                // Selection retains the tested arm position for diagnostics.
                // Publication resolves its ID to the first declared value.
                let mut first = HashMap::default();
                for (index, arm) in ir.arms.iter().enumerate() {
                    let source = *first.entry(&arm.id).or_insert(index);
                    let arm = &ir.arms[source];
                    self.expressions.push(arm.value.clone());
                    let label = Located::value(id, &arm.id);
                    values.push(if arm.value.is_empty() {
                        None
                    } else {
                        match LaneProgram::located(&arm.value, Standard, label) {
                            Ok(program) => Some(program.into()),
                            Err(err) => {
                                invalid_values
                                    .push((index, self.invalid(tests.len() + index, err)));
                                None
                            }
                        }
                    });
                }
                Op::Choose(Choice {
                    tests,
                    first: true,
                    suppress: false,
                    values,
                    invalid_values,
                    output: Some(ir.key.clone()),
                })
            }
            BlockKind::DecisionTable(ir) => Op::Lookup(Arc::new(self.table(id, ir))),
        }
    }

    // A predicate can be either unary or a standalone boolean expression.
    // Headers and outputs always parse as standard expressions.
    fn cell(
        &mut self,
        source: Option<&Key>,
        predicate: Option<ExpressionKind>,
        label: u64,
    ) -> Option<Cell> {
        let source = source.filter(|source| !source.is_empty())?;
        let is_test = predicate.is_some();
        if is_test && source.trim().is_empty() {
            return None;
        }
        let stage = self.expressions.len();
        self.expressions.push(source.clone());
        let kind = predicate.unwrap_or(Standard);
        Some(match LaneProgram::located(source, kind, label) {
            Ok(program) => Cell::new(program, stage),
            Err(error) => {
                // The compiled table dialect reports a bad predicate at the
                // reached rule as a Parse opcode failure. Preserve the original
                // expression and defer publication until this stage faults.
                let error = if is_test {
                    IsolateError::VMError {
                        source: VMError::OpcodeErr {
                            opcode: "Parse".into(),
                            message: error.to_string(),
                        },
                    }
                } else {
                    error
                };
                self.invalid.push((stage, error));
                Cell::invalid(stage)
            }
        })
    }

    fn table(&mut self, id: &str, ir: &DecisionTableIr) -> Lookup {
        let inputs: Vec<_> = ir
            .inputs
            .iter()
            .map(|input| {
                self.cell(
                    input
                        .field
                        .as_ref()
                        .filter(|field| !field.trim().is_empty()),
                    None,
                    Located::field(id, &input.id),
                )
            })
            .collect();
        let outputs = ir
            .outputs
            .iter()
            .map(|col| (col.field.clone(), col.collect))
            .collect();
        let rules = ir
            .rules
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let row_id = row
                    .get(ROW_ID_KEY)
                    .cloned()
                    .unwrap_or_else(|| index.to_string().into());
                let tests = ir
                    .inputs
                    .iter()
                    .zip(&inputs)
                    .map(|(col, field)| {
                        let kind = if field.is_some() { Unary } else { Standard };
                        self.cell(
                            row.get(&col.id),
                            Some(kind),
                            Located::cell(id, &row_id, &col.id),
                        )
                    })
                    .collect();
                let values = ir
                    .outputs
                    .iter()
                    .map(|col| {
                        self.cell(row.get(&col.id), None, Located::cell(id, &row_id, &col.id))
                    })
                    .collect();
                Rule { tests, values }
            })
            .collect();
        let mut lookup = Lookup::new(Mode::Ordered, inputs, outputs, rules);
        // A selected cell is identified by row and column ID. If a scalar
        // and a collection share that ID, every collected cell also writes
        // the scalar at its own position in the publication order.
        let collected: HashSet<_> = ir
            .outputs
            .iter()
            .filter(|col| col.collect && !col.field.is_empty())
            .map(|col| &col.id)
            .collect();
        for (index, col) in ir.outputs.iter().enumerate() {
            if !col.collect && collected.contains(&col.id) {
                lookup.reassign(index);
            }
        }
        lookup
    }
}

// The operator belongs to the preceding condition. Close a nested group
// before applying its last operator to the next condition at the outer depth.
fn reduce(ir: &AssertionIr) -> Vec<Reduce> {
    let mut code = Vec::new();
    let mut stack = Vec::<Option<Reduce>>::new();
    let mut combine = None;
    for (index, condition) in ir.conditions.iter().enumerate() {
        let depth = condition.depth as usize;
        while stack.len() < depth {
            stack.push(combine.take());
        }
        while stack.len() > depth {
            code.extend(stack.pop().unwrap());
        }
        code.push(Reduce::Input(index));
        code.extend(combine);
        combine = Some(match condition.operator {
            ConditionOperator::And => Reduce::All,
            ConditionOperator::Or => Reduce::Any,
        });
    }
    code.extend(stack.into_iter().rev().flatten());
    code
}
