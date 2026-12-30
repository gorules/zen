//! The way of a row through a graph or a policy: which steps run for it and
//! in which order. Rows only part where a step chooses differently for them.
use super::{Arc, Edge, Graph, Link, Op, Policy, Read};
use ahash::{HashMap, HashSet};
use fixedbitset::FixedBitSet;
use smallvec::SmallVec;
use std::hash::Hash;
use std::sync::{OnceLock, RwLock};

/// What a step chose for a row: the hits of a switch, or the blocks which a
/// match or table needs before it can finish.
pub(super) type Choice = SmallVec<[usize; 2]>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Part {
    Whole,
    Choose,
    Finish,
}
#[derive(PartialEq, Eq, Hash)]
pub(super) struct Turn {
    pub index: usize,
    pub part: Part,
    /// The edges by which something arrives.
    pub incoming: SmallVec<[usize; 2]>,
    placed: usize,
}
/// The steps between two choices, and where they lead. Equal ones go on alike,
/// wherever rows came from.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct Course<C> {
    pub turns: Vec<Turn>,
    placed: Vec<usize>,
    last: Option<usize>,
    pub at: C,
}
impl<C> Course<C> {
    fn turn(&mut self, index: usize, part: Part, incoming: SmallVec<[usize; 2]>) {
        self.turns.push(Turn {
            index,
            part,
            incoming,
            placed: self.placed.len(),
        })
    }
    /// What it ran before a turn, or in all, the last one first.
    pub fn before(&self, turn: Option<usize>) -> impl Iterator<Item = usize> + '_ {
        let end = turn.map_or(self.placed.len(), |turn| self.turns[turn].placed);
        self.placed[..end].iter().rev().copied()
    }
    /// The step whose turn was right before this one.
    pub fn previous(&self, turn: usize) -> Option<usize> {
        let before = turn.checked_sub(1).map(|i| self.turns[i].index);
        before.or(self.last)
    }
}

/// Every course is worked out once and kept with the program, by the course
/// before it and the choice at its end.
#[derive(Default)]
pub(super) struct Courses<C> {
    first: OnceLock<Arc<Course<C>>>,
    known: RwLock<Known<C>>,
}
#[derive(Default)]
struct Known<C> {
    next: HashMap<(usize, Choice), Arc<Course<C>>>,
    all: HashSet<Arc<Course<C>>>,
    /// The turns in all of them, and one for each way there.
    size: usize,
}
impl<C> Courses<C> {
    const KEPT: usize = 32_768;
}

/// Steps in one order which suits all rows, and the order for each row.
pub(super) trait Plan {
    type Cursor: Clone + Eq + Hash;
    fn courses(&self) -> &Courses<Self::Cursor>;
    fn start(&self) -> Self::Cursor;
    /// Go on after a choice, up to the next one or the end.
    fn advance(&self, course: &mut Course<Self::Cursor>, choice: &Choice);
    /// Whether a step may ask what ran before it.
    fn remembers(&self) -> bool {
        false
    }
    /// Where a step stands in the order which suits all rows.
    fn rank(&self, index: usize) -> usize {
        index
    }
    fn course(
        &self,
        last: Option<&Course<Self::Cursor>>,
        choice: &Choice,
    ) -> Arc<Course<Self::Cursor>> {
        let mut course = Course {
            turns: vec![],
            placed: vec![],
            last: last.and_then(|c| c.turns.last()).map(|t| t.index),
            at: last.map_or_else(|| self.start(), |c| c.at.clone()),
        };
        self.advance(&mut course, choice);
        Arc::new(course)
    }
    fn first(&self) -> Arc<Course<Self::Cursor>> {
        let first = || self.course(None, &Choice::new());
        self.courses().first.get_or_init(first).clone()
    }
    fn after(&self, last: &Arc<Course<Self::Cursor>>, choice: Choice) -> Arc<Course<Self::Cursor>> {
        let key = (Arc::as_ptr(last) as usize, choice);
        let known = self.courses().known.read().expect("courses");
        if let Some(next) = known.next.get(&key) {
            return next.clone();
        }
        let next = self.course(Some(last), &key.1);
        if known.size >= Courses::<Self::Cursor>::KEPT {
            return known.all.get(&next).cloned().unwrap_or(next);
        }
        drop(known);
        let mut known = self.courses().known.write().expect("courses");
        let next = known.all.get(&next).cloned().unwrap_or(next);
        known.size += 1;
        if known.all.insert(next.clone()) {
            known.size += next.turns.len()
        }
        known.next.entry(key).or_insert(next).clone()
    }
}

/// The walk of V1. A choice which drops a branch starts the walk again, and
/// only nodes seen by the last one count as results.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub(super) struct Walk {
    entry: usize,
    live: FixedBitSet,
    seen: FixedBitSet,
    placed: FixedBitSet,
    chosen: FixedBitSet,
    stack: Vec<usize>,
}
impl Walk {
    fn linked(&self, g: &Graph, node: usize) -> bool {
        let mut links = g.into[node].iter().chain(&g.out[node]);
        links.any(|&l| self.live[l])
    }
    /// Where all that ran leads to a switch and nowhere else, the walk may as
    /// well begin there.
    fn settle(&mut self, g: &Graph, switch: usize) {
        let leads = |i: usize| {
            let mut next = g.out[i].iter().filter(|&&l| self.live[l]).peekable();
            let known = |l: &usize| g.links[*l].to == switch || self.seen[g.links[*l].to];
            self.seen[i] && next.peek().is_some() && next.all(known)
        };
        if self.seen[self.entry] && self.placed.ones().all(|i| !self.linked(g, i) || leads(i)) {
            for i in self.placed.ones() {
                g.out[i].iter().for_each(|&l| self.live.remove(l))
            }
            self.entry = switch;
            self.stack = vec![switch];
            self.seen.clear();
            self.placed.clear();
            self.chosen.clear()
        }
    }
    /// Drop links, and those which then come from nowhere or lead nowhere.
    fn cut(&mut self, g: &Graph, mut links: Vec<usize>) {
        while let Some(link) = links.pop() {
            self.live.remove(link);
            let Link { from, to, .. } = g.links[link];
            for (kept, orphans) in [(&g.into[to], &g.out[to]), (&g.out[from], &g.into[from])] {
                if !kept.iter().any(|&l| self.live[l]) {
                    links.extend(orphans.iter().filter(|&&l| self.live[l]))
                }
            }
        }
    }
}
impl Course<Walk> {
    /// Whether nodes with effects have their turn, or may still have it.
    pub fn serial(&self, g: &Graph, turn: usize) -> bool {
        let at = &self.at;
        let ahead = |i: usize| {
            let open = at.linked(g, i) && !at.placed[i] && !at.stack.is_empty();
            open || self.turns[turn..].iter().any(|t| t.index == i)
        };
        (0..g.nodes.len()).any(|i| g.nodes[i].effects > 0 && ahead(i))
    }
}
impl Plan for Graph {
    type Cursor = Walk;
    fn remembers(&self) -> bool {
        self.history
    }
    fn courses(&self) -> &Courses<Walk> {
        &self.courses
    }
    fn start(&self) -> Walk {
        let none = FixedBitSet::with_capacity(self.nodes.len());
        let mut live = FixedBitSet::with_capacity(self.links.len());
        live.insert_range(..);
        Walk {
            entry: self.entry,
            live,
            seen: none.clone(),
            placed: none.clone(),
            chosen: none,
            stack: vec![self.entry],
        }
    }
    fn advance(&self, course: &mut Course<Walk>, hits: &Choice) {
        let at = &mut course.at;
        if let Some(&switch) = at.stack.last().filter(|_| course.last.is_some()) {
            at.chosen.insert(switch);
            let missed = |&l: &usize| at.live[l] && !self.links[l].admits(hits);
            let missed: Vec<_> = self.out[switch].iter().copied().filter(missed).collect();
            if !missed.is_empty() {
                at.cut(self, missed);
                at.seen.clear();
                at.stack.clear();
                if at.linked(self, at.entry) {
                    at.stack.push(at.entry)
                }
            }
        }
        while let Some(i) = course.at.stack.pop() {
            let at = &mut course.at;
            if at.seen[i] {
                continue;
            }
            let depth = at.stack.len();
            at.stack.push(i);
            let waits = self.into[i].iter().rev().filter(|&&l| at.live[l]);
            let waits = waits.map(|&l| self.links[l].from);
            at.stack.extend(waits.filter(|&from| !at.seen[from]));
            if at.stack.len() > depth + 1 {
                continue;
            }
            let node = &self.nodes[i];
            let choose = node.routes() && !at.chosen[i];
            if !at.placed[i] && (choose || !node.routes()) {
                let arrives = |e: &Edge| at.placed[e.from.0] && e.links.iter().any(|&l| at.live[l]);
                let incoming = node.edges.iter().enumerate();
                let incoming = incoming.filter(|(_, e)| arrives(e)).map(|(k, _)| k);
                let incoming = incoming.collect();
                let part = if choose { Part::Choose } else { Part::Whole };
                course.turn(i, part, incoming)
            }
            if choose {
                return course.at.settle(self, i);
            }
            let at = &mut course.at;
            at.stack.pop();
            at.seen.insert(i);
            if !at.placed.put(i) {
                course.placed.push(i)
            }
            if matches!(node.op, Op::Output(_)) {
                at.stack.clear();
                break;
            }
            let next = self.out[i].iter().rev().filter(|&&l| at.live[l]);
            at.stack.extend(next.map(|&l| self.links[l].to))
        }
        if let Some((edges, _)) = &self.end {
            let at = &course.at;
            let ended = |(_, e): &(usize, &Edge)| at.seen[e.from.0] && at.placed[e.from.0];
            let ended = edges.iter().enumerate().filter(ended).map(|(k, _)| k);
            let ended = ended.collect();
            course.turn(self.nodes.len(), Part::Whole, ended)
        }
    }
}

/// The blocks a goal needs run first, and those of a chosen arm or cell once
/// it is chosen.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub(super) struct Demand {
    asked: FixedBitSet,
    stack: Vec<(usize, Part)>,
}
impl Demand {
    pub fn pending(&self, block: usize) -> bool {
        !self.asked[block]
    }
    fn ask(&mut self, writers: impl DoubleEndedIterator<Item = usize>) {
        self.stack.extend(writers.rev().map(|b| (b, Part::Whole)))
    }
    /// Forget the blocks which nothing ahead can ask for.
    fn settle(&mut self, p: &Policy) {
        let mut ahead = FixedBitSet::with_capacity(p.blocks.len());
        let mut open: Vec<_> = self.stack.iter().map(|(i, _)| *i).collect();
        while let Some(i) = open.pop() {
            if !ahead.put(i) {
                let block = &p.blocks[i];
                open.extend(
                    block
                        .needs
                        .iter()
                        .flat_map(Read::blocks)
                        .chain(block.op.asks()),
                )
            }
        }
        self.asked.intersect_with(&ahead)
    }
}
impl Plan for Policy {
    type Cursor = Demand;
    fn courses(&self) -> &Courses<Demand> {
        &self.courses
    }
    fn start(&self) -> Demand {
        let mut start = Demand {
            asked: FixedBitSet::with_capacity(self.blocks.len()),
            stack: vec![],
        };
        start.ask(self.roots.iter().map(|id| id.0));
        start
    }
    fn advance(&self, course: &mut Course<Demand>, asked: &Choice) {
        course.at.ask(asked.iter().copied());
        while let Some((i, part)) = course.at.stack.pop() {
            let at = &mut course.at;
            let block = &self.blocks[i];
            match part {
                Part::Whole if at.asked.put(i) => {}
                Part::Whole => {
                    at.stack.push((i, Part::Choose));
                    at.ask(block.needs.iter().flat_map(Read::blocks))
                }
                Part::Choose if block.op.asks().next().is_some() => {
                    at.stack.push((i, Part::Finish));
                    at.settle(self);
                    return course.turn(i, part, Default::default());
                }
                Part::Choose => course.turn(i, Part::Whole, Default::default()),
                Part::Finish => course.turn(i, part, Default::default()),
            }
        }
    }
    fn rank(&self, index: usize) -> usize {
        self.ranks[index]
    }
}
impl Policy {
    /// Blocks after everything any of their arms and cells may need.
    pub fn arrange(&mut self) {
        let mut ranks = vec![];
        let mut last = None;
        loop {
            let asked = last.as_ref().and_then(|c: &Arc<Course<_>>| c.turns.last());
            let asked = asked.map(|t| self.blocks[t.index].op.asks().collect());
            let course = self.course(last.as_deref(), &asked.unwrap_or_default());
            ranks.extend(course.turns.iter().map(|t| t.index));
            if course.at.stack.is_empty() {
                break;
            }
            last = Some(course)
        }
        for (rank, block) in ranks.into_iter().enumerate() {
            self.ranks[block] = rank
        }
    }
}
