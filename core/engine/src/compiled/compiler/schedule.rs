use super::*;

impl Op {
    pub(in crate::compiled) fn assignments(&self) -> Option<&[Assignment]> {
        match self {
            Op::Assign(list) => Some(list),
            _ => None,
        }
    }
}
impl Compiler {
    // Addresses are scoped. Two sites share a binding only if every
    // operand has exactly the same address in this program.
    pub(super) fn assignment(
        &mut self,
        scope: Scope,
        root: Slot,
        key: &Name,
        value: &Name,
    ) -> Assignment {
        let target = self.target(root, key);
        let mut source = self.expression(scope, value);
        source.binding = self.binding(&source);
        Assignment { source, target }
    }
    pub(super) fn binding(&mut self, source: &Expr) -> Option<usize> {
        source.linked.as_ref().ok().and_then(|map| {
            let program = self.code[source.id.0].as_ref().ok()?;
            if source.ordered || source.environment.is_some() {
                return None;
            }
            let reads = program
                .reads()
                .map(|d| match d.access {
                    lane::Access::Read(slot) => Some(map[slot]),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            let next = self.bindings.len();
            Some(*self.bindings.entry((source.id, reads)).or_insert(next))
        })
    }
    fn reads(&self, a: &Assignment, mut test: impl FnMut(Slot) -> bool) -> bool {
        let Ok(map) = &a.source.linked else {
            return true;
        };
        self.code[a.source.id.0]
            .as_ref()
            .expect("linked expression")
            .reads()
            .any(|d| match d.access {
                lane::Access::Read(mut s) => {
                    s = map[s];
                    loop {
                        if test(s) {
                            return true;
                        }
                        if matches!(self.slots[s].step, Step::Scope) {
                            return false;
                        }
                        s = self.slots[s].parent
                    }
                }
                _ => true,
            })
    }

    // Record only useful runs. Each run ends before a possible change to
    // an operand, a demand barrier, or an operation with unknown effects.
    pub(super) fn windows(&self, span: Span, steps: Vec<Option<&[Assignment]>>) -> Vec<usize> {
        if steps.len() < 2 {
            return vec![];
        }
        let mut windows = vec![];
        let mut keys = ahash::HashSet::default();
        let mut writes = ahash::HashSet::default();
        let mut parents = ahash::HashSet::default();
        for (lo, hi, ordered) in [
            (0, span.start, false),
            (span.start, span.end, true),
            (span.end, steps.len(), false),
        ] {
            let mut i = lo;
            while i < hi {
                let start = i;
                keys.clear();
                writes.clear();
                parents.clear();
                let mut duplicate = false;
                while i < hi {
                    let Some(list) = steps[i] else { break };
                    let mut ok = true;
                    for a in list {
                        if a.source.binding.is_none()
                            && !self.code[a.source.id.0]
                                .as_ref()
                                .is_ok_and(lane::Program::unconditional)
                        {
                            ok = false;
                            break;
                        }
                        if self.reads(a,|slot|writes.contains(&slot)) ||
                            a.source.linked.as_ref().is_ok_and(|map|self.code[a.source.id.0].as_ref().expect("linked code").reads().any(|d|matches!(d.access,lane::Access::Read(s) if parents.contains(&map[s])))) {
                            ok=false;break
                        }
                        let mut s = a.target.slot;
                        writes.insert(s);
                        while !matches!(self.slots[s].step, Step::Scope) {
                            s = self.slots[s].parent;
                            parents.insert(s);
                        }
                    }
                    if !ok {
                        break;
                    }
                    for a in list {
                        if let Some(key) = a.source.binding {
                            duplicate |= !keys.insert(key)
                        }
                    }
                    i += 1;
                }
                if (ordered && !keys.is_empty()) || duplicate {
                    windows.resize(steps.len(), 0);
                    windows[start] = i - start
                }
                if ordered {
                    break;
                }
                if start == i {
                    i += 1
                }
            }
        }
        windows
    }
    pub(super) fn ready(&self, g: &mut Graph) {
        for n in &mut g.nodes {
            if let Some(list) = n.op.assignments().filter(|_| !n.overlapping) {
                if list.len() > 1 {
                    n.windows = self.windows(
                        n.span,
                        list.iter().map(|a| Some(std::slice::from_ref(a))).collect(),
                    )
                }
            }
            if let Op::Switch(s) = &n.op {
                if matches!(s.mode, Mode::Route | Mode::Routes) {
                    n.fanout.resize_with(s.cases.len(), Vec::new)
                }
            }
        }
        for i in 0..g.nodes.len() {
            let [edge] = g.nodes[i].edges.as_slice() else {
                continue;
            };
            let from = edge.from.0;
            let Some(branch) = edge.branch else { continue };
            let branches = std::mem::take(&mut g.nodes[i].edges[0].branches);
            if branches.is_empty() {
                if let Some(targets) = g.nodes[from].fanout.get_mut(branch) {
                    targets.push(NodeId(i))
                }
            } else {
                for (enabled, targets) in branches.iter().zip(&mut g.nodes[from].fanout) {
                    if *enabled {
                        targets.push(NodeId(i))
                    }
                }
            }
            g.nodes[i].edges[0].branches = branches;
        }
        if g.visits.len() != g.nodes.len() {
            return;
        }
        g.windows = self.windows(
            g.span,
            g.nodes
                .iter()
                .map(|n| {
                    let list = n.op.assignments()?;
                    if n.output != n.value
                        || n.select.is_some()
                        || n.needs_history
                        || n.overlapping
                        || n.edges.len() != 1
                    {
                        return None;
                    }
                    if n.incoming.is_some() && list.iter().any(|a| self.reads(a, |s| s == n.input))
                    {
                        return None;
                    }
                    Some(list)
                })
                .collect(),
        )
    }
}
