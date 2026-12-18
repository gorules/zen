//! Link a function table before execution. Expressions, maps and receivers
//! use the same dependency and lifetime analysis regardless of origin.
use super::*;
use zen_expression::lane::{Region, Wire};
use zen_types::path::DotPath;

impl Source {
    fn reads(&self, mut f: impl FnMut(Slot)) {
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
    // A synthetic parent is only visible through the member scope. Direct
    // field assignments that never read it can use the real receiver. This
    // also applies when observation requires separate publication points.
    fn omit_unused_owner(&mut self) {
        let Some(map) = &self.map else { return };
        let (Some(name), Some((owner, _))) = (&map.name, &map.owner) else {
            return;
        };
        let Some(c) = self.composable() else { return };
        let Some(field) = DotPath::tail(&c.outputs[0], name) else {
            return;
        };
        let observes = |key: &str| {
            DotPath::within(name, key)
                || DotPath::tail(key, name).is_some_and(|p| DotPath::overlaps(owner, p))
        };
        if !DotPath::plain(field)
            || field == owner.as_ref()
            || c.program.program().reads().any(observes)
            || self.observe.iter().flatten().any(|key| observes(key))
        {
            return;
        }
        self.map.as_mut().unwrap().owner = None;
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
            && self.select.is_none()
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

    fn mutates(&self) -> bool {
        let writes = |p: &LaneProgram| p.program().shared_writes || p.program().writes_env;
        self.publish.mode == Write::Assign
            || !self.expose.is_empty()
            || matches!(&self.select,Some(Selector::Expr(p)) if writes(p))
            || match &self.op {
                Op::Host(_) => true,
                Op::Lookup(table) => table.mutable(),
                Op::Compute(c) => writes(&c.program),
                Op::Choose(c) => {
                    c.tests
                        .iter()
                        .any(|t| matches!(t,Test::Expr(p) if writes(p)))
                        || c.values.iter().flatten().any(writes)
                }
                Op::Assert(a) => a.tests.iter().flatten().any(writes),
                _ => false,
            }
    }
}

// A callee can let an input escape by mutating it through another
// reference. Stabilize the affected roots before fan-out. Native scalars
// remain borrowed. An opaque host or a root load can observe all fields.
#[derive(Default, Clone, PartialEq, Eq)]
struct Effects {
    barrier: bool,
    receivers: Vec<Key>,
}

impl Effects {
    fn require(&mut self, path: &str) {
        let root = path.split('.').next().unwrap_or_default();
        if !self.receivers.iter().any(|k| k.as_ref() == root) {
            self.receivers.push(Key::from(root));
        }
    }
    fn reads(&mut self, p: &LaneProgram) {
        for key in p.program().reads() {
            self.require(key);
        }
        if (0..).map_while(|i| p.effects(i)).any(|e| e.reads_root())
            || p.program().shared_writes && p.program().reads().next().is_none()
        {
            self.require("");
        }
    }
    // A pure callee can return one of its inputs. Only chase such
    // references when a later operation can write through the result.
    fn origins(&mut self, step: &Step, bodies: &[Body], seen: &mut [bool]) {
        if let Some(sel) = &step.select {
            let p = match sel {
                Selector::Path(p) | Selector::Expr(p) | Selector::List { program: p, .. } => p,
            };
            self.reads(p);
        } else if let Some(map) = &step.map {
            self.require(&map.path);
        } else if let Op::Call(id) = &step.op {
            if std::mem::replace(&mut seen[*id], true) {
                return;
            }
            for producer in &bodies[*id].steps {
                self.origins(producer, bodies, seen);
            }
        } else {
            for (p, output) in step.op.programs() {
                if output {
                    self.reads(p);
                }
            }
        }
    }
    fn derive(body: &Body, bodies: &[Body], known: &[Self]) -> Self {
        let mut result = Self::default();
        for step in &body.steps {
            let mut escapes = false;
            match &step.op {
                Op::Host(_) => {
                    result.barrier = true;
                    // An opaque handler may write through any nested input.
                    // The host receives a private outer view of these handles.
                    result.require("");
                }
                Op::Validate(_) => result.barrier = true,
                Op::Call(id) => {
                    let child = &known[*id];
                    result.barrier |= child.barrier;
                    escapes = !child.receivers.is_empty();
                    if step.select.is_none() && step.map.is_none() {
                        for key in &child.receivers {
                            result.require(key);
                        }
                    }
                }
                _ => {}
            }
            for (p, _) in step.op.programs() {
                let code = p.program();
                result.barrier |= code.shared_writes || code.draws;
                if code.shared_writes {
                    escapes = true;
                    if step.select.is_none() && step.map.is_none() {
                        result.reads(p);
                    }
                }
            }
            if let Some(sel) = &step.select {
                let p = match sel {
                    Selector::Path(p) | Selector::Expr(p) | Selector::List { program: p, .. } => p,
                };
                result.barrier |= p.program().shared_writes || p.program().draws;
                if escapes || p.program().shared_writes {
                    result.reads(p);
                }
            } else if escapes {
                if let Some(map) = &step.map {
                    result.require(&map.path);
                }
            }
        }
        // A reference may have been introduced by an earlier output.
        // Follow chains of assignments back to their original receivers.
        let mut visited = vec![false; bodies.len()];
        let mut before = 0;
        while before != result.receivers.len() {
            before = result.receivers.len();
            for step in body.steps.iter().rev() {
                let escapes = |path: &str| {
                    result
                        .receivers
                        .iter()
                        .any(|k| k.is_empty() || DotPath::within(path, k))
                };
                let selected = if let Some(path) = &step.publish.path {
                    escapes(path)
                } else {
                    match &step.op {
                        Op::Compute(c) => {
                            c.outputs.is_empty() || c.outputs.iter().any(|k| escapes(k))
                        }
                        Op::Lookup(t) => t.outputs.iter().any(|(k, _)| escapes(k)),
                        Op::Call(_) => true,
                        _ => false,
                    }
                };
                if selected {
                    result.origins(step, bodies, &mut visited);
                }
            }
        }
        result.receivers.sort_unstable();
        result
    }
}

impl Program {
    pub fn link(bodies: Vec<Body>) -> Self {
        // Bottom-up proof. Recursive, cyclic and opaque functions stay
        // non-repeatable even if a particular invocation happens to be pure.
        let mut known = vec![false; bodies.len()];
        let mut effects = vec![Effects::default(); bodies.len()];
        loop {
            let mut changed = false;
            for (id, body) in bodies.iter().enumerate() {
                let next = Effects::derive(body, &bodies, &effects);
                if effects[id] != next {
                    effects[id] = next;
                    changed = true;
                }
                if !known[id] && body.steps.iter().all(|s| s.stable(&known)) {
                    known[id] = true;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mutable = bodies
            .iter()
            .flat_map(|b| b.steps.iter())
            .any(Step::mutates);
        let functions = bodies
            .into_iter()
            .enumerate()
            .map(|(id, mut b)| {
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
                    let Some(map) = step.map.as_mut() else {
                        continue;
                    };
                    map.barrier = match &step.op {
                        Op::Call(target) => effects[*target].barrier,
                        Op::Host(_) | Op::Validate(_) => true,
                        op => op
                            .programs()
                            .iter()
                            .any(|(p, _)| p.program().shared_writes || p.program().draws),
                    };
                }
                Function::link(b, known[id], &known, mutable, &effects[id])
            })
            .collect();
        Self { functions, mutable }
    }
}

impl Function {
    fn link(
        body: Body,
        _repeatable: bool,
        known: &[bool],
        mutable: bool,
        effects: &Effects,
    ) -> Self {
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
        for step in &mut body.steps {
            step.fork = readers[step.dst] > 1;
            step.omit_unused_owner();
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
            if !mutable && step.stable(known) && step.gate.is_none() {
                if let (Op::Call(id), Some(src)) = (&step.op, step.src.direct()) {
                    let joined = matches!(&step.src, Source::Join(_));
                    if let Some(&(_, _, slot, pc, _)) =
                        calls.iter().find(|&&(target, input, _, _, j)| {
                            target == *id && input == src && joined == j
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
        let flow = super::flow::Flow::link(&code, size);
        Self {
            code,
            result: body.result,
            slots: size,
            #[cfg(test)]
            repeatable: _repeatable,
            flow,
            #[cfg(test)]
            barrier: effects.barrier,
            receivers: effects.receivers.clone().into(),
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
                if !DotPath::under(key, name)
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
        step.dst = steps.last()?.dst;
        step.op = Op::Compute(Compute {
            program: region.observed().ok()?,
            outputs,
        });
        Some(Instruction {
            step,
            release: Vec::new(),
            stages: steps.to_vec(),
            reuse: None,
            cache: false,
        })
    }
}
