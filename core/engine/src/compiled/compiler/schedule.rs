use super::*;

impl Op {
    pub(in crate::compiled) fn assignments(&self) -> Option<&Assign> {
        match self {
            Op::Assign(list) => Some(list),
            _ => None,
        }
    }
}
impl Compiler {
    pub(super) fn assignment(
        &mut self,
        scope: Scope,
        root: Slot,
        key: &Name,
        value: &Name,
    ) -> Assignment {
        Assignment {
            target: self.target(root, key),
            source: self.expression(scope, value),
        }
    }
    pub(super) fn fanout(g: &mut Graph) {
        for n in &mut g.nodes {
            if let Op::Switch(s) = &mut n.op {
                if matches!(s.mode, Mode::Route | Mode::Routes) {
                    s.fanout.resize_with(s.cases.len(), Vec::new)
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
            if let Op::Switch(s) = &mut g.nodes[from].op {
                for (k, targets) in s.fanout.iter_mut().enumerate() {
                    if branches.get(k).copied().unwrap_or(k == branch) {
                        targets.push(NodeId(i))
                    }
                }
            }
            g.nodes[i].edges[0].branches = branches;
        }
    }
}
