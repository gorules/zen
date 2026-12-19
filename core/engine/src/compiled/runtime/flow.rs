//! Dependency order for a block of conditional joins. Independent edges have
//! an observable order when a terminal, a fault or a history read intervenes.
//! Exclusive routes and forks with a proven order use normal edge masks.
//! Only a graph where pruning can affect order or visibility needs routes.
use super::*;
use crate::compiled::census::Census;
use std::collections::BTreeMap;

type Pc = usize;
#[derive(Clone, Copy)]
struct ArcTo {
    pc: Pc,
    arm: Option<usize>,
    rank: usize,
}

struct Graph {
    entry: Pc,
    incoming: Vec<Vec<ArcTo>>,
    outgoing: Vec<Vec<ArcTo>>,
}

struct Point {
    slot: Slot,
    terminal: bool,
    branches: bool,
}

pub(super) struct Flow {
    graph: Graph,
    points: Box<[Point]>,
    endings: Box<[Pc]>,
}

pub(crate) fn sequence(inputs: &[Vec<Edge>], entry: Site) -> impl Iterator<Item = Site> {
    // A graph stores node N in slot N + 1. Slot zero is the caller's input.
    let graph = Graph::new(entry.0, inputs.iter().map(Vec::as_slice), |slot| slot.0 - 1);
    let (order, _) = graph.walk(&[], |_, _| true, |_| false);
    order.into_iter().map(Site)
}

impl Graph {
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
    fn ordered(&self) -> bool {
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

    fn walk(
        &self,
        live: &[bool],
        enabled: impl Fn(Pc, Option<usize>) -> bool,
        terminal: impl Fn(Pc) -> bool,
    ) -> (Vec<Pc>, Vec<bool>) {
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
            if terminal(pc) {
                break;
            }
            stack.extend(
                self.outgoing[pc]
                    .iter()
                    .filter(|e| enabled(pc, e.arm))
                    .map(|e| e.pc),
            );
        }
        (order, visited)
    }
}

impl Flow {
    pub fn link(code: &[Instruction], slots: usize) -> Option<Self> {
        let (last, ops) = code.split_last()?;
        let Source::Ending(ends) = &last.step.action.src else {
            return None;
        };
        let entry = ops.iter().position(|i| i.step.action.inherit)?;
        if !ops
            .iter()
            .any(|i| matches!(i.step.action.op, Op::Choose(_)))
        {
            return None;
        }
        let mut producers = vec![0; slots];
        for (pc, op) in ops.iter().enumerate() {
            producers[op.step.action.dst.0] = pc;
        }
        let graph = Graph::new(
            entry,
            ops.iter().map(|i| match &i.step.action.src {
                Source::Join(e) => e.as_slice(),
                _ => &[],
            }),
            |slot| producers[slot.0],
        );
        let connected = graph
            .incoming
            .iter()
            .enumerate()
            .all(|(pc, edges)| edges.is_empty() == (pc == entry));
        let competing = graph.outgoing.iter().enumerate().any(|(pc, next)| {
            if next.len() < 2 {
                return false;
            }
            if matches!(&ops[pc].step.action.op, Op::Choose(c) if c.first) {
                let mut arms = ahash::HashSet::default();
                return next.iter().any(|e| e.arm.is_none() || !arms.insert(e.arm));
            }
            true
        });
        // This is a property of instruction order, independent of which
        // kernels accept a particular input. Only a final terminal can
        // stop this sequence without hiding another producer or sink.
        let (sink, prefix) = ops.split_last()?;
        if connected
            && (!competing
                || matches!(last.step.plan.input, plan::Input::Sink(id, _) if id == sink.step.action.dst)
                    && !prefix.iter().any(|i| i.step.action.terminal)
                    && graph.ordered())
        {
            return None;
        }
        let points = ops
            .iter()
            .zip(&graph.outgoing)
            .map(|(op, edges)| Point {
                slot: op.step.action.dst,
                terminal: op.step.action.terminal,
                branches: edges.iter().any(|e| e.arm.is_some()),
            })
            .collect();
        let endings = ends.iter().map(|edge| producers[edge.slot.0]).collect();
        Some(Self {
            graph,
            points,
            endings,
        })
    }

    // The linked order is topological. Keep only paths connecting an
    // original source to an original sink through the selected arms.
    fn remaining(&self, enabled: impl Fn(Pc, Option<usize>) -> bool) -> (Vec<Pc>, Vec<bool>) {
        let mut live = vec![true; self.points.len()];
        for (pc, parents) in self.graph.incoming.iter().enumerate() {
            live[pc] =
                parents.is_empty() || parents.iter().any(|e| live[e.pc] && enabled(e.pc, e.arm));
        }
        for (pc, children) in self.graph.outgoing.iter().enumerate().rev() {
            live[pc] = live[pc]
                && (children.is_empty()
                    || children.iter().any(|e| live[e.pc] && enabled(pc, e.arm)));
        }
        self.graph
            .walk(&live, enabled, |pc| self.points[pc].terminal)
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
        Census::domain("branch route boundary", rows, 0);
        let mut routes = Self {
            flow,
            pending: BTreeMap::new(),
            current: Vec::new(),
        };
        routes.enqueue(Path {
            rows: (0..rows).collect(),
            tail: (0..flow.points.len()).rev().collect(),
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
        failures: &Faults,
        issued: impl Fn(Slot, usize) -> bool,
        hits: impl Fn(Slot, usize) -> Option<&'v [usize]>,
        hidden: &mut ahash::HashSet<(usize, Slot)>,
    ) {
        let paths = std::mem::take(&mut self.current);
        let flow = self.flow;
        let point = &flow.points[pc];
        if point.terminal {
            return;
        }
        for mut path in paths {
            if failures.any() {
                path.rows.retain(|&r| failures[r].is_none());
            }
            if !point.branches {
                self.enqueue(path);
                continue;
            }
            let mut groups = ahash::HashMap::<&[usize], Vec<usize>>::default();
            for r in path.rows {
                groups
                    .entry(hits(point.slot, r).unwrap_or_default())
                    .or_default()
                    .push(r);
            }
            for (choice, rows) in groups {
                let row = rows[0];
                let tail = if flow.graph.outgoing[pc]
                    .iter()
                    .all(|e| e.arm.is_none_or(|a| choice.contains(&a)))
                {
                    path.tail.clone()
                } else {
                    Census::domain("route pruning", rows.len(), 0);
                    let (mut order, visited) = flow.remaining(|p, arm| {
                        arm.is_none_or(|a| {
                            hits(flow.points[p].slot, row).is_none_or(|h| h.contains(&a))
                        })
                    });
                    // All rows here share the same prefix and choices.
                    // Only an already issued sink can have a stale value
                    // when a different terminal now cuts its path short.
                    for &end in &flow.endings {
                        let slot = flow.points[end].slot;
                        if issued(slot, row) {
                            for &r in &rows {
                                if visited[end] {
                                    hidden.remove(&(r, slot));
                                } else {
                                    hidden.insert((r, slot));
                                }
                            }
                        }
                    }
                    order.reverse();
                    order.retain(|&p| !issued(flow.points[p].slot, row));
                    order
                };
                self.enqueue(Path { rows, tail });
            }
        }
    }
}
