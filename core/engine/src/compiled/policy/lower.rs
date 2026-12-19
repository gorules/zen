//! Resolve all imports and reads while compiling. A writer reachable from a
//! conditional edge needs an invocation-local visitation bit. Other writers
//! are emitted once in dependency order, adjacent in a single root body.
use super::artifact::{Artifact, Iteration};
use super::{PolicyPlan, Site};
use crate::compiled::pinning::Located;
use crate::compiled::runtime::lookup::{Cell, Lookup, Mode, Rule};
use crate::compiled::runtime::{
    Assertion, Body, Choice, Compute, Condition, Id, Key, Map, Need, Op, Program, Reduce, Step,
    Test, Write,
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

struct Writer {
    direct: Vec<Id>,
    step: Step,
}

impl PolicyPlan {
    pub(crate) fn compile(artifact: &Artifact, roots: Vec<Key>) -> Self {
        let mut visible: Vec<_> = artifact.rules().collect();
        visible.sort_unstable_by(|(a, _), (b, _)| {
            (&a.policy_path, &a.block_id).cmp(&(&b.policy_path, &b.block_id))
        });
        let ids: HashMap<_, _> = visible
            .iter()
            .enumerate()
            .map(|(i, (owner, _))| ((*owner).clone(), i))
            .collect();
        let resolve = |key: &str| -> Vec<Id> {
            artifact
                .writers_of_longest_prefix(key)
                .iter()
                .filter_map(|owner| ids.get(owner).copied())
                .collect()
        };
        let roots: Vec<_> = roots.iter().flat_map(|path| resolve(path)).collect();
        let mut sites = Vec::new();
        let mut writers: Vec<Option<Writer>> = (0..visible.len()).map(|_| None).collect();
        let mut mutable = HashSet::default();
        let mut pending = roots.clone();
        while let Some(id) = pending.pop() {
            if writers[id].is_some() {
                continue;
            }
            let (owner, rule) = visible[id];
            let mut site = Site {
                owner: owner.clone(),
                iteration: artifact.iteration(rule),
                expressions: Vec::new(),
                invalid: Vec::new(),
            };
            let mut step = Step::new(0, 0, site.lower(rule));
            step.site = Some(sites.len());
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
            step.observe = Some(operands);
            if !matches!(step.op, Op::Copy) {
                step.publish.mode = Write::Assign;
            }
            let mut direct = Vec::new();
            if let Some(plan) = artifact.read_plans.get(owner) {
                direct.extend(plan.unconditional.iter().flat_map(|key| resolve(key)));
                // For a single receiver, output reads are demanded in selected
                // cell order. Siblings share a sorted union before any commits.
                let mut union = BTreeMap::<Key, Vec<Condition>>::new();
                let mut require = |key: &Key, condition: Condition| {
                    if site.iteration.is_some() {
                        union.entry(key.clone()).or_default().push(condition);
                    } else {
                        step.needs.push(Need {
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
                    step.needs.push(Need {
                        any,
                        targets: resolve(&key),
                    });
                }
                step.needs.retain_mut(|need| {
                    need.targets
                        .retain(|&target| target != id && !direct.contains(&target));
                    !need.targets.is_empty()
                });
                if site.iteration.is_none() && matches!(rule.kind, BlockKind::Match(_)) {
                    // Only one arm can win for a given row. Different arms with
                    // the same ordered dependencies share a single selection.
                    let mut arms = Vec::<Need>::new();
                    for need in std::mem::take(&mut step.needs) {
                        if let Some(prior) = arms.last_mut().filter(|prev| prev.any == need.any) {
                            prior.targets.extend(need.targets);
                        } else {
                            arms.push(need);
                        }
                    }
                    for arm in arms {
                        if let Some(prior) =
                            step.needs.iter_mut().find(|p| p.targets == arm.targets)
                        {
                            prior.any.extend(arm.any);
                        } else {
                            step.needs.push(arm);
                        }
                    }
                }
            }
            pending.extend(direct.iter().copied());
            for need in &step.needs {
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
            writers[id] = Some(Writer { direct, step });
        }
        let mut derived_dates = Vec::new();
        for writer in writers.iter().flatten() {
            if sites[writer.step.site.unwrap()].iteration.is_some() {
                continue;
            }
            if artifact.input_schema.has_dates() {
                if let Op::Compute(compute) = &writer.step.op {
                    if let Some((root, _)) = compute.outputs[0].split_once('.') {
                        if artifact.input_schema.root(root)
                            && compute.program.program().reads().any(|input| {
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
            let site = &sites[writer.step.site.unwrap()];
            let rule = &artifact.rule_by_ref[&site.owner];
            bindings(&mut writer.step, &site.iteration, &mutable, rule, artifact);
        }
        order_member_reads(&mut writers, &sites, artifact);
        Self {
            program: link(roots, writers),
            sites,
            derived_dates,
        }
    }
}

fn link(roots: Vec<Id>, mut writers: Vec<Option<Writer>>) -> Program {
    // Transitive static predecessors of a conditional writer can themselves
    // be requested out of order by another arm. Give them the same identity
    // wherever they are reached, including from a later unconditional root.
    let mut dynamic: Vec<_> = writers
        .iter()
        .flatten()
        .flat_map(|w| &w.step.needs)
        .flat_map(|need| need.targets.iter().copied())
        .collect();
    let mut body = vec![0; writers.len()];
    let mut code = vec![Body::default()];
    while let Some(id) = dynamic.pop() {
        if body[id] != 0 {
            continue;
        }
        body[id] = code.len();
        code.push(Body::default());
        dynamic.extend(writers[id].as_ref().unwrap().direct.iter().copied());
    }
    for writer in writers.iter_mut().flatten() {
        for need in &mut writer.step.needs {
            for target in &mut need.targets {
                *target = body[*target];
            }
        }
    }
    let mut seen = vec![false; writers.len()];
    let mut stack: Vec<_> = roots.into_iter().rev().map(|i| (i, false)).collect();
    while let Some((id, emit)) = stack.pop() {
        if emit {
            code[0].steps.push(writers[id].take().unwrap().step);
        } else if !std::mem::replace(&mut seen[id], true) {
            if body[id] != 0 {
                code[0]
                    .steps
                    .push(Step::new(0, 0, Op::Demand(vec![body[id]])));
            } else {
                stack.push((id, true));
                let deps = &writers[id].as_ref().unwrap().direct;
                stack.extend(deps.iter().rev().map(|&i| (i, false)));
            }
        }
    }
    for (id, writer) in writers.into_iter().enumerate() {
        let Some(writer) = writer else { continue };
        let steps = &mut code[body[id]].steps;
        if !writer.direct.is_empty() {
            let targets = writer.direct.into_iter().map(|i| body[i]).collect();
            steps.push(Step::new(0, 0, Op::Demand(targets)));
        }
        steps.push(writer.step);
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
    step: &mut Step,
    iteration: &Option<Iteration>,
    mutable: &HashSet<Key>,
    rule: &Block,
    artifact: &Artifact,
) {
    let outputs = destinations(rule);
    let alias = outputs.iter().any(|key| mutable.contains(*key));
    let mut expose = Vec::<Key>::new();
    let mut ordered = false;
    let mut inspect = |program: &LaneProgram, escapes: bool| {
        let p = program.program();
        if escapes && program.effects(0).is_some_and(|e| e.reads_root()) {
            ordered = true;
            expose.push(Key::from(""));
        }
        for key in p.reads() {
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
                ordered |= synthetic
                    || key == entity.as_ref()
                    || zen_types::path::DotPath::overlaps(key, path);
            }
            if escapes
                && (mutable.contains(key) || alias)
                && !p.itemized(key)
                && (p.shared_writes
                    || !p.scalar_outputs()
                        && (alias || crate::compiled::runtime::indexed_field(program) != Some(key)))
                && !expose.iter().any(|path| path.as_ref() == key)
            {
                expose.push(Key::from(key));
            }
        }
    };
    for (program, escapes) in step.op.programs() {
        inspect(program, escapes);
    }
    step.expose = expose;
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
        if !step.needs.is_empty()
            || step
                .expose
                .iter()
                .any(|key| zen_types::path::DotPath::under(key, name))
        {
            step.expose.push(path.clone());
        }
        // The same referenced object can occupy multiple positions.
        ordered |= artifact.reference_fields.iter().any(|f| f.path == *path);
        step.map = Some(Map {
            name: Some(name.clone()),
            path: path.clone(),
            owner: owner.as_ref().and_then(|field| {
                path.rsplit_once('.')
                    .map(|(parent, _)| (field.clone(), Key::from(parent)))
            }),
            singleton: true,
            ordered,
            barrier: false,
        });
    }
}

// A filtered list can retain the same receivers as its input. When a map
// observes that list, each sibling sees the preceding commits through it.
// Follow escaped collection values through singleton assignments, including
// imports and conditional results. A reduction that only reads item fields
// cannot publish an alias of its input items.
fn order_member_reads(writers: &mut [Option<Writer>], sites: &[Site], artifact: &Artifact) {
    let mut aliases = HashMap::<Key, HashSet<Key>>::default();
    for map in writers.iter().flatten().filter_map(|w| w.step.map.as_ref()) {
        if !map.ordered {
            aliases.entry(map.path.clone()).or_default();
        }
    }
    if aliases.is_empty() {
        return;
    }
    let mut links = HashMap::<Key, HashSet<Key>>::default();
    for writer in writers.iter().flatten().filter(|w| w.step.map.is_none()) {
        let site = &sites[writer.step.site.unwrap()];
        let outputs = destinations(&artifact.rule_by_ref[&site.owner]);
        for (program, escapes) in writer.step.op.programs() {
            if !escapes {
                continue;
            }
            let code = program.program();
            for key in code.reads() {
                if code.source_items(key).is_some_and(|items| !items.escapes) {
                    continue;
                }
                links
                    .entry(Key::from(key))
                    .or_default()
                    .extend(outputs.iter().copied().cloned());
            }
        }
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
    for writer in writers.iter_mut().flatten() {
        let Some(map) = writer.step.map.as_mut().filter(|map| !map.ordered) else {
            continue;
        };
        let names = &aliases[&map.path];
        if !names.is_empty() {
            map.ordered = writer.step.op.programs().iter().any(|(program, _)| {
                program.program().reads().any(|key| {
                    names
                        .iter()
                        .any(|alias| zen_types::path::DotPath::overlaps(key, alias))
                })
            });
        }
    }
}

impl Site {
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
                        program,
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
                            Ok(program) => Test::Expr(program),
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
                            Ok(program) => Some(program),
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
        lookup.reassign = ir
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, col)| !col.collect && collected.contains(&col.id))
            .map(|(index, _)| index)
            .collect();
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
