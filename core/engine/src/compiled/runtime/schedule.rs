use crate::compiled::{
    compiler::graph::GraphPlan as Program,
    program::{Id, Instruction, Port},
};
use zen_expression::Variable;

/// A cursor is only needed when control flow depends on data. Removing a
/// switch edge also removes newly unreachable ancestors and descendants.
pub(super) struct Cursor {
    pub values: Vec<Option<Variable>>,
    pub last: Option<Id>,
    pub next: Option<Id>,
    seen: Vec<bool>,
    edges: Vec<bool>,
    pending: Vec<Id>,
    pc: usize,
}
impl Cursor {
    pub fn new(p: &Program) -> Self {
        let graph = p.linear.is_none();
        Self {
            values: vec![None; p.code.steps.len()],
            last: None,
            next: Some(p.input),
            seen: if graph {
                vec![false; p.code.steps.len()]
            } else {
                vec![]
            },
            edges: if graph {
                vec![true; p.edges.len()]
            } else {
                vec![]
            },
            pending: vec![],
            pc: 0,
        }
    }
    pub fn incoming<'a>(&'a self, p: &'a Program, i: Id) -> impl Iterator<Item = Id> + 'a {
        p.code[i]
            .binding
            .incoming
            .iter()
            .rev()
            .filter(|&&e| self.edges.is_empty() || self.edges[e])
            .map(|&e| p.edges[e].0)
    }
    pub fn read(&self, p: &Program, i: Id) -> Variable {
        if p.linear.is_some() {
            if let [j] = p.code[i].access.inputs.as_slice() {
                return self.values[j.0]
                    .as_ref()
                    .filter(|v| v.is_object() || v.is_array())
                    .cloned()
                    .unwrap_or_else(Variable::empty_object);
            }
        }
        let mut values = self
            .incoming(p, i)
            .filter_map(|j| self.values[j.0].as_ref());
        let mut v = match values.next() {
            Some(v) if v.is_object() || v.is_array() => v.clone(),
            _ => Variable::empty_object(),
        };
        for x in values {
            v = v.merge_clone(x);
        }
        v
    }
    pub fn branch(&mut self, p: &Program, id: Id, selected: &[usize]) {
        let mut remove: Vec<_> = p.code[id]
            .binding
            .outgoing
            .iter()
            .copied()
            .filter(|&e| !p.handles[e].iter().any(|arm| selected.contains(arm)))
            .collect();
        if remove.is_empty() {
            return;
        }
        while let Some(e) = remove.pop() {
            if !std::mem::take(&mut self.edges[e]) {
                continue;
            }
            let (from, to) = p.edges[e];
            for (side, other) in [
                (
                    &p.code[from].binding.outgoing,
                    &p.code[from].binding.incoming,
                ),
                (&p.code[to].binding.incoming, &p.code[to].binding.outgoing),
            ] {
                if side.iter().all(|&e| !self.edges[e]) {
                    remove.extend(other.iter().copied().filter(|&e| self.edges[e]));
                }
            }
        }
        self.seen.fill(false);
        self.pending.clear();
        if p.code[p.input]
            .binding
            .outgoing
            .iter()
            .any(|&e| self.edges[e])
        {
            self.pending.push(p.input);
        } else {
            self.values[p.input.0] = None;
        }
    }
    pub fn advance(&mut self, p: &Program, id: Id) {
        self.last = Some(id);
        self.next = None;
        if matches!(p.code[id].op, Instruction::Bind(Port::Output)) {
            return;
        }
        if let Some(chain) = &p.linear {
            self.pc += 1;
            self.next = chain.get(self.pc).copied();
            return;
        }
        if self.values[p.input.0].is_none() {
            return;
        }
        if self.pending.last() != Some(&p.input) {
            self.seen[id.0] = true;
            self.pending.extend(
                p.code[id]
                    .binding
                    .outgoing
                    .iter()
                    .rev()
                    .filter(|&&e| self.edges[e])
                    .map(|&e| p.edges[e].1),
            );
        }
        while let Some(i) = self.pending.pop() {
            if self.seen[i.0] {
                continue;
            }
            let s = &p.code[i];
            if s.binding
                .incoming
                .iter()
                .any(|&e| self.edges[e] && !self.seen[p.edges[e].0 .0])
            {
                self.pending.push(i);
                self.pending.extend(
                    s.binding
                        .incoming
                        .iter()
                        .rev()
                        .filter(|&&e| self.edges[e] && !self.seen[p.edges[e].0 .0])
                        .map(|&e| p.edges[e].0),
                );
                continue;
            }
            self.seen[i.0] = true;
            if self.values[i.0].is_none() {
                self.next = Some(i);
                return;
            }
            self.pending.extend(
                s.binding
                    .outgoing
                    .iter()
                    .rev()
                    .filter(|&&e| self.edges[e])
                    .map(|&e| p.edges[e].1),
            );
        }
    }
    pub fn finish(&self, p: &Program) -> Variable {
        let mut value = Variable::empty_object();
        for (i, s) in p.code.steps.iter().enumerate() {
            let i = Id(i);
            if s.binding
                .outgoing
                .iter()
                .any(|&e| self.edges.is_empty() || self.edges[e])
            {
                continue;
            }
            if p.linear.is_none() && !self.seen[i.0] {
                continue;
            }
            if let Some(v) = &self.values[i.0] {
                value.merge(v);
            }
        }
        value
    }
}
