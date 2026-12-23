use super::*;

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
            let (from, gate) = (edge.from.0, edge.gate.clone());
            if let Op::Switch(s) = &mut g.nodes[from].op {
                let targets = s.fanout.iter_mut().enumerate();
                for (_, targets) in targets.filter(|(k, _)| gate.admits(&[*k])) {
                    targets.push(NodeId(i))
                }
            }
        }
    }
}
