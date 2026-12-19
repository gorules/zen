//! Link a function table before execution. Expressions, maps and receivers
//! use the same dependency and lifetime analysis regardless of origin.
use super::effects::Effects;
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

impl Op {
    pub(crate) fn programs(&self) -> Vec<(&LaneProgram, bool)> {
        let mut result = Vec::new();
        match self {
            Op::Compute(c) => result.push((&c.program, true)),
            Op::Assert(a) => result.extend(a.tests.iter().flatten().map(|p| (p, false))),
            Op::Choose(c) => {
                for test in &c.tests {
                    if let Test::Expr(p) = test {
                        result.push((p, false));
                    }
                }
                result.extend(c.values.iter().flatten().map(|p| (p, true)));
            }
            Op::Lookup(table) => {
                for cell in table
                    .inputs
                    .iter()
                    .chain(table.rules.iter().flat_map(|r| &r.tests))
                    .flatten()
                {
                    if let Some(p) = &cell.program {
                        result.push((p, false))
                    }
                }
                for cell in table.rules.iter().flat_map(|r| &r.values).flatten() {
                    if let Some(p) = &cell.program {
                        result.push((p, true))
                    }
                }
            }
            _ => {}
        }
        result
    }
}

impl Step {
    // A direct item store can replace a column when the item itself and
    // its synthetic owner are unobservable. Check every predicate and value,
    // including table cells, before dropping the wrapper.
    fn bind_member(&mut self) {
        let Some(map) = &self.map else { return };
        let Some(name) = &map.name else { return };
        if !map.singleton
            || !matches!(
                self.op,
                Op::Compute(_) | Op::Choose(_) | Op::Lookup(_) | Op::Assert(_)
            )
            || map.path.is_empty()
            || map.ordered
            || map.barrier
            || self.publish.mode != Write::Assign
            || self.publish.path.is_some()
            || self.select.is_some()
            || self.history
            || !self.needs.is_empty()
            || !self.expose.is_empty()
            || !self.retain.is_empty()
            || self.access.items.is_empty()
            || !self.access.writes.first().is_some_and(|write| {
                DotPath::tail(&write.path, &map.path).is_some_and(DotPath::plain)
            })
            || self.access.items.iter().any(|write| {
                write.tree
                    || !DotPath::plain(&write.path)
                    || map
                        .owner
                        .as_ref()
                        .is_some_and(|(key, _)| key == &write.path)
            })
            || self.access.writes.iter().any(|write| {
                write.tree
                    || write.path != map.path
                        && !DotPath::tail(&write.path, &map.path).is_some_and(DotPath::plain)
            })
        {
            return;
        }
        let observes = |key: &str| {
            key.is_empty()
                || DotPath::within(name, key)
                || DotPath::overlaps(&map.path, key)
                || map.owner.as_ref().is_some_and(|(owner, _)| {
                    DotPath::tail(key, name).is_some_and(|p| DotPath::overlaps(owner, p))
                })
        };
        if self.op.programs().iter().any(|(program, _)| {
            let p = program.program();
            p.needs_scope() || p.shared_writes || p.reads().any(observes)
        }) || self.observe.iter().flatten().any(|key| observes(key))
        {
            return;
        }
        self.member_fields = true;
        // A single pure calculation has no later cells that could
        // observe a write through the synthetic owner on dynamic rows.
        if self.composable().is_some() {
            self.map.as_mut().unwrap().owner = None;
        }
    }

    fn composable(&self) -> Option<&Compute> {
        let Op::Compute(c) = &self.op else {
            return None;
        };
        let p = c.program.program();
        if p.needs_scope()
            || !p.timeless()
            || p.shared_writes
            || p.writes_env
            || p.chain
            || c.outputs.len() != 1
            || c.outputs[0].is_empty()
            || self.publish.path.is_some()
            || self.publish.mode == Write::Replace
            || self.select.is_some()
            || self.remember.is_some()
            || self.fork
            || self.terminal
            || self.history
            || !self.needs.is_empty()
            || !self.expose.is_empty()
            || self.map.as_ref().is_some_and(|m| {
                m.ordered || m.barrier || m.name.is_none() || self.publish.mode != Write::Assign
            })
            || self.src.direct().is_none()
        {
            return None;
        }
        Some(c)
    }

    fn stable(&self, known: &[bool]) -> bool {
        !self.history
            && self.needs.is_empty()
            && self.map.is_none()
            && (self.select.is_none()
                || matches!(
                    (&self.op, &self.select),
                    (Op::Call(_), Some(Selector::Path(_)))
                ))
            && match &self.op {
                Op::Copy => true,
                Op::Compute(c) => {
                    let p = c.program.program();
                    p.timeless() && !p.shared_writes && !p.writes_env && !p.draws
                }
                Op::Call(id) => known.get(*id) == Some(&true),
                _ => false,
            }
    }
}

impl Program {
    pub fn link(mut bodies: Vec<Body>) -> Self {
        // Bottom-up proof. Recursive, cyclic and opaque functions stay
        // non-repeatable even if a particular invocation happens to be pure.
        let mut known = vec![false; bodies.len()];
        let effects = Effects::link(&mut bodies);
        loop {
            let mut changed = false;
            for (id, body) in bodies.iter().enumerate() {
                if !known[id] && body.steps.iter().all(|s| s.stable(&known)) {
                    known[id] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut functions: Vec<_> = bodies
            .into_iter()
            .zip(effects)
            .enumerate()
            .map(|(id, (mut b, effects))| {
                for step in &mut b.steps {
                    if step.publish.mode == Write::Patch && step.map.is_none() {
                        if let Some(Selector::Expr(program)) = &step.select {
                            step.retain.extend(program.program().reads().map(Key::from));
                        }
                        let selector = match &step.select {
                            Some(Selector::Path(p)) => p.path(),
                            _ => None,
                        };
                        for (program, output) in step.op.programs() {
                            if !output {
                                continue;
                            }
                            for key in program.program().reads() {
                                // Resolve the destination in the caller's coordinates.
                                // A conditional can return a receiver, including one
                                // nested inside a newly constructed output object.
                                let overlaps = |field: &str| match &step.publish.path {
                                    Some(root) => {
                                        DotPath::tail(key, root)
                                            .is_some_and(|tail| DotPath::overlaps(tail, field))
                                            || DotPath::within(root, key)
                                    }
                                    None => DotPath::overlaps(key, field),
                                };
                                let aliases = match &step.op {
                                    Op::Compute(c) => {
                                        c.outputs.is_empty()
                                            || c.outputs.iter().any(|k| overlaps(k))
                                    }
                                    Op::Lookup(t) => t.outputs.iter().any(|(k, _)| overlaps(k)),
                                    _ => false,
                                };
                                if !aliases
                                    && program.path().is_none()
                                    && selector.is_none()
                                    && key.contains('.')
                                {
                                    continue;
                                }
                                let path = if let Some(prefix) = selector {
                                    Key::from(format!("{prefix}.{key}"))
                                } else {
                                    Key::from(key)
                                };
                                if !step.retain.contains(&path) {
                                    step.retain.push(path);
                                }
                            }
                        }
                    }
                }
                Function::link(b, known[id], &known, effects)
            })
            .collect();
        bindings::link(&mut functions);
        Self { functions }
    }
}

impl Function {
    fn link(body: Body, _repeatable: bool, known: &[bool], mut effects: Effects) -> Self {
        let mut size = body.result + 1;
        for step in &body.steps {
            size = size.max(step.dst + 1);
            step.src.reads(|id| size = size.max(id + 1));
        }
        let mut body = body;
        let mut readers = vec![0usize; size];
        for step in &body.steps {
            if let Source::Join(edges) = &step.src {
                for edge in edges {
                    readers[edge.slot] += 1;
                }
            }
        }
        // A projection of unmodified input cannot acquire a new declared
        // date. Follow only direct copies in a read-only activation. Schema
        // validation, computes, joins and opaque calls break the proof.
        let mut forwarded = vec![false; size];
        forwarded[0] = !effects.host && effects.writes.is_empty() && !effects.history;
        for step in &mut body.steps {
            step.fork = readers[step.dst] > 1;
            step.bind_member();
            let source = step.src.direct().is_some_and(|src| forwarded[src])
                && step.needs.is_empty()
                && !step.history;
            step.forwarded = source
                && matches!(step.op, Op::Call(_))
                && !matches!(step.select, Some(Selector::Expr(_)))
                && step.map.as_ref().is_none_or(|m| m.name.is_none());
            forwarded[step.dst] = source
                && matches!(step.op, Op::Copy)
                && step.select.is_none()
                && step.map.is_none()
                && step.publish == Publish::default();
        }
        let mut last = vec![0; size];
        for (at, step) in body.steps.iter().enumerate() {
            step.src.reads(|id| last[id] = at);
        }
        last[body.result] = usize::MAX;
        let history = body.steps.iter().any(|step| step.history);
        let mut code = Vec::<Instruction>::new();
        let mut start = 0;
        let mut calls = Vec::<(Id, Slot, Slot, usize, bool)>::new();
        while start < body.steps.len() {
            let step = &body.steps[start];
            let mut end = start + 1;
            if !history && step.composable().is_some() {
                while let Some(next) = body.steps.get(end) {
                    let prev = &body.steps[end - 1];
                    if next.composable().is_none()
                        || next.src.direct() != Some(prev.dst)
                        || next.map != step.map
                        || next.gate != step.gate
                        || next.publish != step.publish
                        || (prev.dst != next.dst && last[prev.dst] > end)
                        || next.context != step.context
                    {
                        break;
                    }
                    end += 1;
                }
            }
            if end > start + 1 {
                if let Some(merged) = Self::fuse(&body.steps[start..end]) {
                    code.push(merged);
                    start = end;
                    calls.clear();
                    continue;
                }
            }
            let mut reuse = None;
            calls.retain(|&(_, input, dst, _, _)| input != step.dst && dst != step.dst);
            if step.stable(known)
                && step.access.writes.is_empty()
                && step.publish.mode != Write::Assign
                && step.gate.is_none()
            {
                if let (Op::Call(id), Some(src)) = (&step.op, step.src.direct()) {
                    let joined = matches!(&step.src, Source::Join(_));
                    fn selector(op: &Step) -> Option<&str> {
                        match &op.select {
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
                        reuse = Some(slot);
                        code[pc].cache = true;
                    } else if src != step.dst {
                        calls.push((*id, src, step.dst, code.len(), joined));
                    }
                }
            }
            code.push(Instruction {
                branch: None,
                block: None,
                step: step.clone(),
                stages: Vec::new(),
                release: Vec::new(),
                reuse,
                cache: false,
            });
            start += 1;
        }
        // Recompute users after rewriting, including masks and shared calls.
        let mut uses = vec![None; size];
        for (pc, op) in code.iter().enumerate() {
            op.step.src.reads(|id| uses[id] = Some(pc));
            uses[op.step.dst] = Some(pc);
            if let Some(slot) = op.reuse {
                uses[slot] = Some(pc);
            }
        }
        for (pc, op) in code.iter().enumerate() {
            for stage in &op.stages {
                uses[stage.dst].get_or_insert(pc);
            }
        }
        for (id, at) in uses.into_iter().enumerate() {
            if id != body.result {
                if let Some(pc) = at {
                    code[pc].release.push(id);
                }
            }
        }
        // An observed choice is published to history only when it is
        // a sink or at least one outgoing arm survives pruning.
        if code
            .iter()
            .any(|i| i.step.remember.is_some() && matches!(i.step.op, Op::Choose(_)))
        {
            let mut arms = vec![Vec::new(); size];
            for op in &code {
                if let Source::Join(edges) = &op.step.src {
                    for e in edges {
                        if let Some(a) = e.arm {
                            arms[e.slot].push(a);
                        }
                    }
                }
            }
            for op in &mut code {
                if op.step.remember.is_some() {
                    op.step.remember_arms = std::mem::take(&mut arms[op.step.dst]);
                }
            }
        }
        for op in &mut code {
            for step in std::iter::once(&mut op.step).chain(&mut op.stages) {
                step.inputs = registers::Layout::link(step);
            }
        }
        let flow = super::flow::Flow::link(&code, size);
        if flow.as_ref().is_none_or(flow::Flow::ordered) {
            registers::Branch::link(&mut code, size, body.result, &effects.receivers);
        }
        if flow.is_none() {
            registers::Block::link(&mut code, &effects.receivers);
        }
        Self {
            observe_calls: false,
            writer: None,
            code,
            result: body.result,
            slots: size,
            #[cfg(test)]
            repeatable: _repeatable,
            flow,
            #[cfg(test)]
            barrier: effects.barrier,
            receivers: std::mem::take(&mut effects.receivers).into(),
            effects,
        }
    }

    fn fuse(steps: &[Step]) -> Option<Instruction> {
        let mut region = Region::default();
        let mut outputs = Vec::<Key>::new();
        for step in steps {
            let c = step.composable()?;
            let key = &c.outputs[0];
            if outputs.iter().any(|old| DotPath::overlaps(old, key)) {
                return None;
            }
            // A patch merges existing objects. Forwarding its raw value
            // would bypass publication. The runtime also checks the input
            // shape before forwarding into a previously absent field.
            // A dotted assignment can be a no-op under a non-object
            // ancestor or write through an alias observed by another load.
            if let Some(map) = &step.map {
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
                if !step.member_fields
                    || !DotPath::under(key, name)
                    || c.program
                        .program()
                        .reads()
                        .any(|input| !DotPath::under(input, name) && !sibling(input))
                {
                    return None;
                }
                if let Some((owner, _)) = &map.owner {
                    if DotPath::within(DotPath::tail(key, name)?, owner)
                        || c.program.program().reads().any(|input| {
                            DotPath::tail(input, name)
                                .is_some_and(|tail| DotPath::within(tail, owner))
                        })
                    {
                        return None;
                    }
                }
            }
            if step.gate.as_ref().is_some_and(|g| DotPath::within(g, key)) {
                return None;
            }
            let mut inputs = Vec::new();
            for input in c.program.program().reads() {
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
            region.embed("", &c.program, 0, inputs);
            outputs.push(key.clone());
        }
        let mut step = steps[0].clone();
        for stage in &steps[1..] {
            for key in &stage.retain {
                if !step.retain.contains(key) {
                    step.retain.push(key.clone());
                }
            }
        }
        let mut access = (*step.access).clone();
        for stage in &steps[1..] {
            access.writes.extend_from_slice(&stage.access.writes);
            access.items.extend_from_slice(&stage.access.items);
        }
        step.access = Arc::new(access);
        step.dst = steps.last()?.dst;
        step.op = Op::Compute(Compute {
            program: region.observed().ok()?,
            outputs,
        });
        Some(Instruction {
            branch: None,
            block: None,
            step,
            release: Vec::new(),
            stages: steps.to_vec(),
            reuse: None,
            cache: false,
        })
    }
}
