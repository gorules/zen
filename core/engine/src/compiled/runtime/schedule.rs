use crate::compiled::compiler::graph::{Id, Op, Program};
use std::sync::Arc;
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
            values: vec![None; p.steps.len()],
            last: None,
            next: Some(p.input),
            seen: if graph {
                vec![false; p.steps.len()]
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
        p.steps[i]
            .incoming
            .iter()
            .rev()
            .filter(|&&e| self.edges.is_empty() || self.edges[e])
            .map(|&e| p.edges[e].0)
    }
    pub fn read(&self, p: &Program, i: Id) -> Variable {
        if p.linear.is_some() {
            if let [j] = p.versions[i].inputs.as_slice() {
                return self.values[*j]
                    .as_ref()
                    .filter(|v| v.is_object() || v.is_array())
                    .cloned()
                    .unwrap_or_else(Variable::empty_object);
            }
        }
        let mut values = self.incoming(p, i).filter_map(|j| self.values[j].as_ref());
        let mut v = match values.next() {
            Some(v) if v.is_object() || v.is_array() => v.clone(),
            _ => Variable::empty_object(),
        };
        for x in values {
            v = v.merge_clone(x);
        }
        v
    }
    pub fn branch(&mut self, p: &Program, id: Id, handles: &[Arc<str>]) {
        let mut remove: Vec<_> = p.steps[id]
            .outgoing
            .iter()
            .copied()
            .filter(|&e| {
                p.content.edges[e]
                    .source_handle
                    .as_ref()
                    .is_none_or(|h| !handles.contains(h))
            })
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
                (&p.steps[from].outgoing, &p.steps[from].incoming),
                (&p.steps[to].incoming, &p.steps[to].outgoing),
            ] {
                if side.iter().all(|&e| !self.edges[e]) {
                    remove.extend(other.iter().copied().filter(|&e| self.edges[e]));
                }
            }
        }
        self.seen.fill(false);
        self.pending.clear();
        if p.steps[p.input].outgoing.iter().any(|&e| self.edges[e]) {
            self.pending.push(p.input);
        } else {
            self.values[p.input] = None;
        }
    }
    pub fn advance(&mut self, p: &Program, id: Id) {
        self.last = Some(id);
        self.next = None;
        if matches!(p.steps[id].op, Op::Output) {
            return;
        }
        if let Some(chain) = &p.linear {
            self.pc += 1;
            self.next = chain.get(self.pc).copied();
            return;
        }
        if self.values[p.input].is_none() {
            return;
        }
        if self.pending.last() != Some(&p.input) {
            self.seen[id] = true;
            self.pending.extend(
                p.steps[id]
                    .outgoing
                    .iter()
                    .rev()
                    .filter(|&&e| self.edges[e])
                    .map(|&e| p.edges[e].1),
            );
        }
        while let Some(i) = self.pending.pop() {
            if self.seen[i] {
                continue;
            }
            let s = &p.steps[i];
            if s.incoming
                .iter()
                .any(|&e| self.edges[e] && !self.seen[p.edges[e].0])
            {
                self.pending.push(i);
                self.pending.extend(
                    s.incoming
                        .iter()
                        .rev()
                        .filter(|&&e| self.edges[e] && !self.seen[p.edges[e].0])
                        .map(|&e| p.edges[e].0),
                );
                continue;
            }
            self.seen[i] = true;
            if self.values[i].is_none() {
                self.next = Some(i);
                return;
            }
            self.pending.extend(
                s.outgoing
                    .iter()
                    .rev()
                    .filter(|&&e| self.edges[e])
                    .map(|&e| p.edges[e].1),
            );
        }
    }
    pub fn finish(&self, p: &Program) -> Variable {
        let mut value = Variable::empty_object();
        for (i, s) in p.steps.iter().enumerate() {
            if s.outgoing
                .iter()
                .any(|&e| self.edges.is_empty() || self.edges[e])
            {
                continue;
            }
            if p.linear.is_none() && !self.seen[i] {
                continue;
            }
            if let Some(v) = &self.values[i] {
                value.merge(v);
            }
        }
        value
    }
}
