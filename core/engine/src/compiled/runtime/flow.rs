//! Dependency order for a block of conditional joins. Independent edges have
//! an observable order when a terminal, a fault or a history read intervenes.
//! Exclusive routes use the normal linear schedule and edge masks. Where
//! sibling routes can compete, prune resolved edges before choosing the next
//! instruction. A new order never implies evaluating an operand twice.
use super::*;
use std::collections::BTreeMap;

type Pc = usize;
#[derive(Clone, Copy)]
struct ArcTo {
    pc: Pc,
    arm: Option<usize>,
    rank: usize,
}

pub(super) struct Flow {
    entry: Pc,
    incoming: Vec<Vec<ArcTo>>,
    outgoing: Vec<Vec<ArcTo>>,
}

pub(crate) fn sequence(inputs: &[Vec<Edge>], entry: usize) -> Vec<usize> {
    let flow = Flow::new(entry, inputs.iter().map(Vec::as_slice), |slot| slot - 1);
    flow.walk(&[], |_, _| true)
}

impl Flow {
    fn new<'a>(
        entry: Pc,
        edges: impl Iterator<Item = &'a [Edge]>,
        producer: impl Fn(Slot) -> Pc,
    ) -> Self {
        let incoming: Vec<Vec<_>> = edges
            .map(|edges| {
                edges
                    .iter()
                    .map(|e| ArcTo {
                        pc: producer(e.slot),
                        arm: e.arm,
                        rank: e.rank,
                    })
                    .collect()
            })
            .collect();
        let mut outgoing = vec![vec![]; incoming.len()];
        for (pc, parents) in incoming.iter().enumerate() {
            for edge in parents {
                outgoing[edge.pc].push(ArcTo { pc, ..*edge });
            }
        }
        for children in &mut outgoing {
            children.sort_by_key(|e| std::cmp::Reverse(e.rank));
        }
        Self {
            entry,
            incoming,
            outgoing,
        }
    }

    pub fn link(code: &[Instruction], slots: usize) -> Option<Self> {
        let entry = code.iter().position(|i| i.step.inherit)?;
        let (last, ops) = code.split_last()?;
        if !matches!(last.step.src, Source::Ending(_))
            || !ops.iter().any(|i| matches!(i.step.op, Op::Choose(_)))
        {
            return None;
        }
        let mut producers = vec![0; slots];
        for (pc, op) in ops.iter().enumerate() {
            producers[op.step.dst] = pc;
        }
        let flow = Self::new(
            entry,
            ops.iter().map(|i| match &i.step.src {
                Source::Join(e) => e.as_slice(),
                _ => &[],
            }),
            |slot| producers[slot],
        );
        let competing = flow.outgoing.iter().enumerate().any(|(pc, next)| {
            if next.len() < 2 {
                return false;
            }
            if matches!(&ops[pc].step.op, Op::Choose(c) if c.first) {
                return next
                    .iter()
                    .enumerate()
                    .any(|(k, e)| next[..k].iter().any(|old| old.arm == e.arm));
            }
            true
        });
        (competing
            || flow
                .incoming
                .iter()
                .enumerate()
                .any(|(pc, edges)| pc != entry && edges.is_empty()))
        .then_some(flow)
    }

    // Several forks can share a join without any of the inner forks
    // reconverging first. Pruning a tree preserves its preorder if both
    // ways of reaching a sibling agree: the outgoing stack visits whole
    // subtrees in PC order, and the join pulls their leaves in that order.
    // Check contiguous subtrees too: sorted siblings alone would allow
    // interleaved cousins to move ahead of a fault when an arm is removed.
    fn ordered_tree(&self) -> bool {
        let Some(join) = self.incoming.iter().position(|parents| parents.len() > 1) else {
            return false;
        };
        if !self.incoming[join].iter().rev().map(|e| e.pc).is_sorted()
            || self.incoming[join + 1..]
                .iter()
                .enumerate()
                .any(|(i, parents)| parents.len() != 1 || parents[0].pc != join + i)
        {
            return false;
        }
        let mut end = vec![0; join];
        for pc in (0..join).rev() {
            let children = &self.outgoing[pc];
            if children.is_empty() || self.incoming[pc].len() != usize::from(pc != 0) {
                return false;
            }
            let mut next = pc + 1;
            for edge in children.iter().rev() {
                if edge.pc == join && children.len() == 1 {
                    break;
                }
                if edge.pc != next || next >= join {
                    return false;
                }
                next = end[next];
            }
            end[pc] = next;
        }
        end.first() == Some(&join)
    }

    // A pruned route can use the linked order only if every live arm
    // reaches the same continuation. The first arm is chosen by outgoing
    // rank. The rest are pulled from the join's dependency stack in reverse
    // incoming order. Check that both choices agree, even after pruning the
    // previous first arm. Collapse inner forks before checking outer ones.
    pub fn ordered(&self) -> bool {
        if self.entry != 0 {
            return false;
        }
        if self.ordered_tree() {
            return true;
        }
        let mut exit = vec![None; self.outgoing.len()];
        for (pc, next) in self.outgoing.iter().enumerate().rev() {
            if (self.incoming[pc].is_empty() != (pc == self.entry))
                || (next.is_empty() != (pc + 1 == self.outgoing.len()))
                || next.iter().any(|e| e.pc <= pc)
            {
                return false;
            }
            if next.len() <= 1 {
                exit[pc] = next.first().map(|e| e.pc);
                continue;
            }
            let mut previous = pc;
            let mut join = None;
            for (i, edge) in next.iter().rev().enumerate() {
                let mut node = edge.pc;
                if next.len() > 2 && node <= previous {
                    return false;
                }
                previous = node;
                let mut parent = pc;
                while self.incoming[node].len() == 1
                    || (parent != pc && self.outgoing[parent].len() > 1)
                {
                    parent = node;
                    let Some(end) = exit[node] else { return false };
                    node = end;
                }
                let parents = &self.incoming[node];
                if parents.len() != next.len()
                    || next.len() > 2
                        && (parent == pc || parents[parents.len() - i - 1].pc != parent)
                    || join.is_some_and(|j| j != node)
                {
                    return false;
                }
                join = Some(node);
            }
            exit[pc] = join;
        }
        true
    }

    fn walk(&self, live: &[bool], enabled: impl Fn(Pc, Option<usize>) -> bool) -> Vec<Pc> {
        let mut visited = vec![false; self.incoming.len()];
        let active = |pc| live.is_empty() || live[pc];
        let mut stack = vec![self.entry];
        let mut order = Vec::new();
        while let Some(pc) = stack.pop() {
            if visited[pc] || !active(pc) {
                continue;
            }
            let mut waiting = false;
            for e in &self.incoming[pc] {
                if !visited[e.pc] && active(e.pc) && enabled(e.pc, e.arm) {
                    if !waiting {
                        stack.push(pc);
                        waiting = true;
                    }
                    stack.push(e.pc);
                }
            }
            if waiting {
                continue;
            }
            visited[pc] = true;
            order.push(pc);
            stack.extend(
                self.outgoing[pc]
                    .iter()
                    .filter(|e| enabled(pc, e.arm))
                    .map(|e| e.pc),
            );
        }
        order
    }

    // The linked order is topological. Keep only paths connecting an
    // original source to an original sink through the selected arms.
    fn remaining(&self, enabled: impl Fn(Pc, Option<usize>) -> bool) -> Vec<Pc> {
        let mut live = vec![true; self.incoming.len()];
        for (pc, parents) in self.incoming.iter().enumerate() {
            live[pc] =
                parents.is_empty() || parents.iter().any(|e| live[e.pc] && enabled(e.pc, e.arm));
        }
        for (pc, children) in self.outgoing.iter().enumerate().rev() {
            live[pc] = live[pc]
                && (children.is_empty()
                    || children.iter().any(|e| live[e.pc] && enabled(pc, e.arm)));
        }
        self.walk(&live, enabled)
    }
}

struct Path {
    rows: Vec<usize>,
    // Remaining instructions in reverse order.
    tail: Vec<Pc>,
}

// Priority by linked PC lets paths meet again at a common successor. All
// cohorts at a PC are issued together, including nested calls and lookups.
pub(super) struct Routes<'a> {
    flow: &'a Flow,
    pending: BTreeMap<Pc, Vec<Path>>,
    current: Vec<Path>,
}

impl<'a> Routes<'a> {
    pub fn new(flow: &'a Flow, rows: usize) -> Self {
        let mut routes = Self {
            flow,
            pending: BTreeMap::new(),
            current: Vec::new(),
        };
        routes.enqueue(Path {
            rows: (0..rows).collect(),
            tail: (0..flow.incoming.len()).rev().collect(),
        });
        routes
    }
    fn enqueue(&mut self, mut path: Path) {
        if !path.rows.is_empty() {
            if let Some(pc) = path.tail.pop() {
                self.pending.entry(pc).or_default().push(path);
            }
        }
    }
    pub fn take(&mut self, mask: &mut [bool]) -> Option<Pc> {
        let (pc, paths) = self.pending.pop_first()?;
        mask.fill(false);
        self.current = paths;
        for path in &self.current {
            for &row in &path.rows {
                mask[row] = true;
            }
        }
        Some(pc)
    }

    pub fn advance<'v>(
        &mut self,
        pc: Pc,
        terminal: impl Fn(Pc) -> bool,
        failed: impl Fn(usize) -> bool,
        issued: impl Fn(Pc, usize) -> bool,
        hits: impl Fn(Pc, usize) -> Option<&'v [usize]>,
        mut visible: impl FnMut(usize, &[Pc]),
    ) {
        let paths = std::mem::take(&mut self.current);
        if terminal(pc) {
            return;
        }
        let branch = self.flow.outgoing[pc].iter().any(|e| e.arm.is_some());
        for mut path in paths {
            path.rows.retain(|&r| !failed(r));
            if !branch {
                self.enqueue(path);
                continue;
            }
            let mut groups = ahash::HashMap::<&[usize], Vec<usize>>::default();
            for r in path.rows {
                groups
                    .entry(hits(pc, r).unwrap_or_default())
                    .or_default()
                    .push(r);
            }
            for (choice, rows) in groups {
                let row = rows[0];
                let tail = if self.flow.outgoing[pc]
                    .iter()
                    .all(|e| e.arm.is_none_or(|a| choice.contains(&a)))
                {
                    path.tail.clone()
                } else {
                    let mut order = self.flow.remaining(|p, arm| {
                        arm.is_none_or(|a| hits(p, row).is_none_or(|h| h.contains(&a)))
                    });
                    if let Some(last) = order.iter().position(|&p| terminal(p)) {
                        order.truncate(last + 1);
                    }
                    for &r in &rows {
                        visible(r, &order);
                    }
                    order.reverse();
                    order.retain(|&p| !issued(p, row));
                    order
                };
                self.enqueue(Path { rows, tail });
            }
        }
    }
}
