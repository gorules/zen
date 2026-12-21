//! Link a function table before execution. Expressions, maps and receivers
//! use the same dependency and lifetime analysis regardless of origin.
use super::effects::Effects;
use super::observation::RequestSharing;
use super::*;
use zen_expression::lane::{Region, Wire};
use zen_types::path::DotPath;

impl Source {
    pub(super) fn reads(&self, mut f: impl FnMut(Slot)) {
        match self {
            Self::Slot(id) => f(*id),
            Self::Join(edges) | Self::Ending(edges) => {
                for edge in edges {
                    f(edge.slot)
                }
            }
        }
    }
    pub fn direct(&self) -> Option<Slot> {
        match self {
            Self::Slot(id) => Some(*id),
            Self::Join(edges) if edges.len() == 1 && edges[0].arm.is_none() => Some(edges[0].slot),
            _ => None,
        }
    }
}

impl LinkedStep {
    pub(super) fn new(
        logical: Step,
        mut access: effects::Access,
        callee: Option<&Effects>,
    ) -> Self {
        let proof = proof::Operation::derive(&logical, &mut access, callee);
        let plan = plan::Execution::link(&logical, &access, &proof);
        Self {
            inputs: registers::Layout::link(&logical.action, &plan.choice),
            plan,
            proof,
            memo: plan::Memo::Once,
            action: logical.action,
            observation: logical.observation,
            probes: Default::default(),
            access: Box::new(access),
            dates: Default::default(),
            binding: bindings::Binding::None,
            remember_arms: Vec::new(),
            fork: None,
            retain: Vec::new(),
            expose: logical.shared,
        }
    }

    fn composable(&self) -> bool {
        self.fork.is_none() && self.proof.fusion()
    }
}

impl Choice {
    fn predicates(&self) -> Option<Vec<Option<LaneProgram>>> {
        self.tests
            .iter()
            .map(|test| match test {
                Test::Expr(p) => Some(Some(p.lane().clone())),
                Test::Always => Some(None),
                Test::Invalid(_) => None,
            })
            .collect()
    }

    // A switch retains its outgoing masks. Only the predicate work is
    // fused. First-hit selectors stop at the winner, collect tests have
    // independent fault masks so a rejected predicate cannot hide another.
    pub(super) fn routing(&self) -> Option<Box<Expression>> {
        if !self.suppress
            || self.output.is_some()
            || !self.values.is_empty()
            || self
                .tests
                .iter()
                .any(|t| matches!(t, Test::Expr(p) if p.root()))
        {
            return None;
        }
        let tests = self.predicates()?;
        let effective = tests.iter().take_while(|t| !self.first || t.is_some());
        if effective.flatten().count() < 2 {
            return None;
        }
        let program = if self.first {
            Region::selector(&tests)?
        } else {
            let mut region = Region::default();
            for test in tests {
                match test {
                    Some(test) => region.embed("", &test, 0, Vec::new()),
                    None => region.push(zen_expression::lane::Term::text("true"), Vec::new()),
                };
            }
            region.predicates().ok()?
        };
        let expr = Expression::from(program);
        expr.columns()?;
        Some(Box::new(expr))
    }
}

impl Program {
    pub fn link(bodies: Vec<Body>) -> Self {
        let (bodies, dependencies) = Effects::link(bodies);
        let (mut functions, retire): (Vec<_>, Vec<_>) = bodies
            .into_iter()
            .map(|(effects, body)| Function::link(body, effects))
            .unzip();
        // First allocate straight bodies so call binding can prove their
        // contracts. Masked regions then compose those bodies with the
        // original post-fusion slot lifetimes. A straight caller must not
        // jump over a newly linked masked entry.
        let calls = dependencies.called.contains(&true);
        for (id, function) in functions.iter_mut().enumerate() {
            if !dependencies.called[id] && !dependencies.demanded[id] {
                plan::ItemReturn::link(function);
                if function.effects.transitions && !function.effects.calls {
                    let _ = function.link_register_entry();
                }
            }
        }
        bindings::link(&mut functions, dependencies);
        if calls {
            registers::Inline::prepare(&mut functions);
        }
        for (id, uses) in retire.into_iter().enumerate() {
            // Inline::prepare has identified every potential embedded
            // call, including ones that may defer a child's ending.
            if functions[id].effects.calls {
                if let Some(input) = proof::Ending::forward(&functions[id], &functions) {
                    functions[id].code.last_mut().unwrap().step.plan.input = input;
                }
            }
            registers::Branch::link(&mut functions, Id(id), &uses);
        }
        if calls {
            registers::Inline::link(&mut functions);
        }
        let request_sharing = match functions.get(Id::ROOT.0) {
            Some(root) if root.carry_trace && root.receivers.is_empty() => {
                // The mapping proof excludes host effects, history,
                // mutations and competing writes. For a child, also
                // require a single list at a fresh top-level destination.
                // If that name exists, the edit pricer needs independent
                // request and input handles even for an empty array.
                match root.mapped_root {
                    Some(_) if !root.effects.calls => RequestSharing::AllowDetached,
                    Some(mapped) if mapped.nested_list => {
                        let target = &root.code[mapped.pc()].step.action.publish.path;
                        RequestSharing::MappedOutput(target.clone().expect("linked list field"))
                    }
                    _ => RequestSharing::PackedOnly,
                }
            }
            _ => RequestSharing::Separate,
        };
        Self {
            functions,
            request_sharing,
        }
    }
}

impl Function {
    // Share the straight interval proof with call binding. A graph with
    // an input pass can carry its frozen version through the register
    // interval to the output. Members, live receivers and routed joins
    // never acquire this entry.
    pub(super) fn link_register_entry(&mut self) -> Option<proof::RegisterCall> {
        let entry = proof::RegisterCall::derive(self);
        self.carry_trace |= self.effects.transitions && entry.is_some_and(|p| p.start() != 0);
        entry
    }

    fn link(mut body: Body<LinkedStep>, mut effects: Effects) -> (Self, Vec<Option<usize>>) {
        let mut size = body.result.0 + 1;
        for step in &body.steps {
            size = size.max(step.action.dst.0 + 1);
            step.action.src.reads(|id| size = size.max(id.0 + 1));
        }
        let mut capture = true;
        let mut observed_loop = false;
        let mut plain_sites = true;
        for step in &mut body.steps {
            // Anonymous expression loops and table patches can carry
            // their immutable input across mapping and publication.
            // Replacing tables project only the new output. Named stores
            // still sample live receivers.
            let mapped = step.observation.full()
                && (matches!(step.action.op, Op::Compute(_))
                    || matches!(step.action.op, Op::Lookup(_))
                        && step.action.publish.mode == Write::Patch)
                && step
                    .action
                    .map
                    .as_ref()
                    .is_some_and(|m| m.name.is_none() && !m.singleton);
            observed_loop |= mapped;
            // Keep independent snapshots for nested edits. Sharing an
            // unchanged empty container inside a patched object can
            // change the price of replacing the whole object in V1.
            plain_sites &= if mapped {
                step.action
                    .publish
                    .path
                    .as_deref()
                    .is_some_and(|path| DotPath::plain(path) && path != "$nodes")
            } else {
                matches!(
                    step.plan.view,
                    plan::ResultView::Parent | plan::ResultView::Results
                ) && step.action.publish.path.is_none()
            };
            step.plan
                .history
                .specialize(&effects, step.proof.detached_history);
            step.plan.selector_history.specialize(
                &effects,
                matches!(&step.action.select, Some(Selector::Path(_))),
            );
            // Even a guarded or traced return cannot inspect snapshots
            // created after its sole history read. Trace events are separate.
            if effects
                .root_return
                .as_ref()
                .is_some_and(|r| r.dst == step.action.dst)
            {
                capture = false;
            }
            if capture {
                step.plan.save = plan::Save::link(&step.action, &effects);
            }
            // A single calculation has no later cell which could observe
            // a preceding write through the synthetic owner on dynamic rows.
            if step.proof.member.is_some() && step.composable() {
                step.action.map.as_mut().unwrap().owner = None;
            } else if step.access.owner_store {
                // A replacement may alias the original parent, even via
                // another input name. Stabilize it once per parent before
                // binding any item wrappers or selecting a table wave.
                let map = step.action.map.as_ref().expect("named owner destination");
                let (_, parent) = map.owner.as_ref().expect("linked owner");
                if !step.expose.contains(parent) {
                    step.expose.push(parent.clone());
                }
            }
        }
        let mut last = vec![0; size];
        for (at, step) in body.steps.iter().enumerate() {
            step.action.src.reads(|id| last[id.0] = at);
        }
        last[body.result.0] = usize::MAX;
        let history = body.steps.iter().any(|step| step.action.history.needed());
        let mut code = Vec::<Instruction>::new();
        // Borrow the remaining window to prove a fusion, then move the
        // original operations into the instruction or its fallback stages.
        let mut remaining = body.steps.into_iter();
        let mut start = 0;
        let mut calls = Vec::<(Id, Slot, Slot, usize, bool)>::new();
        while let Some(step) = remaining.as_slice().first() {
            let window = remaining.as_slice();
            let mut end = 1;
            if !history && step.composable() {
                while let Some(next) = window.get(end) {
                    let prev = &window[end - 1];
                    if !next.composable()
                        || next.action.src.direct() != Some(prev.action.dst)
                        || next.action.map != step.action.map
                        || next.action.gate != step.action.gate
                        || next.action.publish != step.action.publish
                        || (prev.action.dst != next.action.dst
                            && last[prev.action.dst.0] > start + end)
                        || next.action.context != step.action.context
                        || window[..end].iter().any(|old| {
                            DotPath::overlaps(
                                &old.action.op.columns_written()[0],
                                &next.action.op.columns_written()[0],
                            )
                        })
                    {
                        break;
                    }
                    end += 1;
                }
            }
            // Selection and publication alone can share one Lane issue.
            if end > 1 || !history && step.composable() && matches!(step.action.op, Op::Choose(_)) {
                if let Some(mut merged) = Self::fuse(&window[..end]) {
                    let guard = plan::Forward::link(&merged);
                    if guard == plan::Forward::Patch {
                        merged.plan.publication = plan::Publication::PatchStages;
                    }
                    let stages: Vec<_> = remaining.by_ref().take(end).collect();
                    let probes = observation::ProbePlan::link(stages.iter());
                    code.push(Instruction {
                        schedule: proof::Schedule::derive(&merged, &effects.receivers),
                        branch: None,
                        block: None,
                        step: merged,
                        release: Vec::new(),
                        fusion: Some(Fusion {
                            stages,
                            guard,
                            probes,
                            forwarding: Default::default(),
                        }),
                    });
                    start += end;
                    calls.clear();
                    continue;
                }
            }
            let mut memo = plan::Memo::Once;
            calls.retain(|&(_, input, dst, _, _)| {
                input != step.action.dst && dst != step.action.dst
            });
            if step.proof.repeatable
                && step.access.writes.is_empty()
                && step.action.publish.mode != Write::Assign
                && step.action.gate.is_none()
            {
                if let (Op::Call(id), Some(src)) = (&step.action.op, step.action.src.direct()) {
                    let joined = matches!(&step.action.src, Source::Join(_));
                    fn selector(op: &LinkedStep) -> Option<&str> {
                        match &op.action.select {
                            Some(Selector::Path(p)) => p.path(),
                            _ => None,
                        }
                    }
                    if let Some(&(_, _, slot, pc, _)) =
                        calls.iter().find(|&&(target, input, _, pc, j)| {
                            target == *id
                                && input == src
                                && joined == j
                                && selector(&code[pc].step) == selector(step)
                        })
                    {
                        memo = plan::Memo::Reuse(slot);
                        code[pc].step.memo = plan::Memo::Save;
                    } else if src != step.action.dst {
                        calls.push((*id, src, step.action.dst, code.len(), joined));
                    }
                }
            }
            let mut step = remaining.next().unwrap();
            step.memo = memo;
            code.push(Instruction {
                schedule: proof::Schedule::derive(&step, &effects.receivers),
                branch: None,
                block: None,
                step,
                release: Vec::new(),
                fusion: None,
            });
            start += 1;
        }
        // Recompute users after rewriting, including masks and shared calls.
        let mut uses = vec![None; size];
        for (pc, op) in code.iter().enumerate() {
            op.step.action.src.reads(|id| uses[id.0] = Some(pc));
            uses[op.step.action.dst.0] = Some(pc);
            if let Some(slot) = op.step.memo.source() {
                uses[slot.0] = Some(pc);
            }
        }
        for (pc, op) in code.iter().enumerate() {
            for stage in op.stages() {
                uses[stage.action.dst.0].get_or_insert(pc);
            }
        }
        uses[body.result.0] = None;
        for (index, &at) in uses.iter().enumerate() {
            if let Some(pc) = at {
                code[pc].release.push(Slot(index));
            }
        }
        for op in &mut code {
            op.step.plan.input.retire(&op.release);
            if let Some(fusion) = &mut op.fusion {
                if fusion.guard == plan::Forward::Members
                    && op.step.action.gate.is_none()
                    && op.step.plan.input.direct().1.transfers()
                {
                    fusion.guard = plan::Forward::Promote;
                }
            }
        }
        // An observed choice is published to history only when it is
        // a sink or at least one outgoing arm survives pruning.
        if code
            .iter()
            .any(|i| i.step.action.remember.is_some() && matches!(i.step.action.op, Op::Choose(_)))
        {
            let mut arms = vec![Vec::new(); size];
            for op in &code {
                if let Source::Join(edges) = &op.step.action.src {
                    for e in edges {
                        if let Some(a) = e.arm {
                            arms[e.slot.0].push(a);
                        }
                    }
                }
            }
            for op in &mut code {
                if op.step.action.remember.is_some() {
                    op.step.remember_arms = std::mem::take(&mut arms[op.step.action.dst.0]);
                }
            }
        }
        let flow = super::flow::Flow::link(&code, size);
        if flow.is_none() {
            registers::Block::link(&mut code);
        }
        let scratch = scratch::Plan::link(size, &code);
        let function = Self {
            // Projected calls can omit fields still visible in the trace.
            carry_trace: effects.transitions
                && effects.frozen
                && (effects.calls
                    || observed_loop && plain_sites && !effects.host && flow.is_none()),
            mapped_root: None,
            demand_targets: plan::Targets::link(&effects.writes, effects.history),
            intake: plan::Intake::link(&effects),
            writer: None,
            code,
            result: body.result,
            scratch,
            flow,
            receivers: std::mem::take(&mut effects.receivers).into(),
            effects,
        };
        (function, uses)
    }

    fn fuse(steps: &[LinkedStep]) -> Option<LinkedStep> {
        let mut region = Region::default();
        let mut outputs = Vec::<Key>::new();
        let mut choices = Vec::new();
        let mut first_site = steps.len();
        for step in steps {
            let key = &step.action.op.columns_written()[0];
            let mut reads = smallvec::SmallVec::<[&str; 4]>::new();
            step.action.op.expressions(|p, _| reads.extend(p.reads()));
            // A patch merges existing objects. Forwarding its raw value
            // would bypass publication. The runtime also checks the input
            // shape before forwarding into a previously absent field.
            // A dotted assignment can be a no-op under a non-object
            // ancestor or write through an alias observed by another load.
            if let Some(map) = &step.action.map {
                let name = map.name.as_deref()?;
                // A sibling of the list in its parent can be broadcast to
                // every item. The parent cannot itself be one of its items.
                // Never follow another path that may alias a written item.
                let sibling = |key: &str| {
                    let Some((base, _)) = map.path.rsplit_once('.') else {
                        return false;
                    };
                    key != map.path.as_ref()
                        && key != name
                        && DotPath::tail(key, base).is_some_and(DotPath::plain)
                };
                if step.proof.member.is_none()
                    || !DotPath::under(key, name)
                    || reads
                        .iter()
                        .copied()
                        .any(|input| !DotPath::under(input, name) && !sibling(input))
                {
                    return None;
                }
                if let Some((owner, _)) = &map.owner {
                    if DotPath::within(DotPath::tail(key, name)?, owner)
                        || reads.iter().copied().any(|input| {
                            DotPath::tail(input, name)
                                .is_some_and(|tail| DotPath::within(tail, owner))
                        })
                    {
                        return None;
                    }
                }
            }
            if step
                .action
                .gate
                .as_ref()
                .is_some_and(|g| DotPath::within(g, key))
            {
                return None;
            }
            let mut inputs = Vec::new();
            for input in reads {
                let link = if let Some(i) = outputs.iter().position(|k| &**k == input) {
                    Wire::Stage(i)
                } else {
                    if outputs.iter().any(|old| DotPath::overlaps(old, input)) {
                        return None;
                    }
                    Wire::Column(Arc::from(input))
                };
                inputs.push((Arc::from(input), link));
            }
            match &step.action.op {
                Op::Compute(c) => {
                    region.embed("", c.program.lane(), 0, inputs);
                }
                Op::Choose(c) => {
                    let tests = c.predicates()?;
                    let values: Vec<_> = c
                        .values
                        .iter()
                        .map(|v| v.as_ref().map(|p| p.lane().clone()))
                        .collect();
                    region.choice_bound("", first_site, &tests, &values, inputs)?;
                    choices.push(plan::MatchSite {
                        first: first_site,
                        stage: outputs.len(),
                    });
                    first_site = first_site.checked_add(tests.len().checked_mul(2)?)?;
                }
                _ => unreachable!("composable writer"),
            }
            outputs.push(key.clone());
        }
        let first = &steps[0];
        let op = Op::Compute(Compute {
            program: region.observed().ok()?.into(),
            outputs,
        });
        let mut fused = Step::new(Slot::INPUT, steps.last()?.action.dst, op);
        fused.action.src = first.action.src.clone();
        fused.action.map = first.action.map.clone();
        fused.action.publish = first.action.publish.clone();
        fused.action.gate = first.action.gate.clone();
        fused.action.context = first.action.context;
        fused.action.inherit = first.action.inherit;
        fused.observation = first.observation.clone();

        let mut access = (*first.access).clone();
        let mut retain = first.retain.clone();
        for stage in &steps[1..] {
            access.writes.extend_from_slice(&stage.access.writes);
            access.items.extend_from_slice(&stage.access.items);
            access.mutates_receivers |= stage.access.mutates_receivers;
            for key in &stage.retain {
                if !retain.contains(key) {
                    retain.push(key.clone());
                }
            }
        }
        let mut step = LinkedStep::new(fused, access, None);
        if !choices.is_empty() {
            step.plan.choice = plan::ChoiceDelivery::Fused(choices.into());
        }
        // Validate the generated code as well as the constituent programs.
        // Observation requirements were checked for every retained source.
        if step.action.map.is_some() && step.proof.member.is_none() {
            return None;
        }
        if let (Some(member), plan::Operands::Members(inputs)) =
            (&step.proof.member, &mut step.plan.operands)
        {
            for stage in &steps[1..] {
                inputs.observe(member, &stage.observation);
            }
        }
        step.retain = retain;
        Some(step)
    }
}
