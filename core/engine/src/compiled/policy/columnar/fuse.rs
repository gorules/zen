use super::access::Access;
use super::{Pass, Sheet};
use crate::compiled::census::Census;
use crate::compiled::core::special::Shared;
use crate::compiled::leaf::{Array, Bits, Leaf, Store};
use crate::compiled::policy::blocks::Operator;
use crate::compiled::policy::schedule::{End, Event, Segment};
use crate::compiled::policy::{Native, PolicyPlan};
use crate::policy::blocks::{AssertionIr, BlockKind};
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use zen_expression::lane::{LaneProgram, Term};

type Lanes = Shared<Vec<usize>, Option<Arc<Fused>>>;

#[derive(Default)]
pub(crate) struct Fusions {
    // Member fusion has additional sibling-read restrictions.
    groups: [Lanes; 2],
    access: OnceLock<Box<[OnceLock<Option<Access>>]>>,
    units: OnceLock<Box<[[OnceLock<Result<Unit, &'static str>>; 2]]>>,
}

#[derive(Clone, Copy)]
pub(super) struct Span {
    pub block: usize,
    pub start: usize,
    pub len: usize,
}

struct Item<'p> {
    units: smallvec::SmallVec<[Span; 2]>,
    gate: Option<usize>,
    domain: Option<Option<usize>>,
    written: Writes<'p>,
}

// A fusion group can write the same path repeatedly, but cannot write
// both a parent and its child. Index wide groups once they outgrow a scan.
#[derive(Clone, Copy, PartialEq)]
enum Write {
    Exact(bool),
    Nested,
}

#[derive(Default)]
struct Writes<'p> {
    small: smallvec::SmallVec<[&'p (Arc<str>, bool); 2]>,
    index: Option<Box<ahash::HashMap<&'p str, Write>>>,
}

impl<'p> Writes<'p> {
    fn insert(index: &mut ahash::HashMap<&'p str, Write>, (path, readable): &'p (Arc<str>, bool)) {
        for (i, _) in path.match_indices('.') {
            index.insert(&path[..i], Write::Nested);
        }
        index
            .entry(path.as_ref())
            .and_modify(|w| {
                if let Write::Exact(old) = w {
                    *old &= *readable;
                }
            })
            .or_insert(Write::Exact(*readable));
    }

    fn push(&mut self, write: &'p (Arc<str>, bool)) {
        if let Some(index) = &mut self.index {
            Self::insert(index, write);
        } else {
            self.small.push(write);
            if self.small.len() == 16 {
                let mut index = Box::default();
                for entry in self.small.drain(..) {
                    Self::insert(&mut index, entry);
                }
                self.index = Some(index);
            }
        }
    }

    fn related(&self, path: &str) -> Option<Write> {
        if let Some(index) = &self.index {
            if let Some(write) = index.get(path) {
                return Some(*write);
            }
            return path
                .match_indices('.')
                .any(|(i, _)| matches!(index.get(&path[..i]), Some(Write::Exact(_))))
                .then_some(Write::Nested);
        }
        let mut found = None;
        for (other, readable) in &self.small {
            match Sheet::related(path, other) {
                None => {}
                Some(Ordering::Equal) if *readable => found = Some(Write::Exact(true)),
                Some(Ordering::Equal) => return Some(Write::Exact(false)),
                Some(_) => return Some(Write::Nested),
            }
        }
        found
    }
}

pub(crate) struct Fused {
    pub program: LaneProgram,
    pub sinks: Vec<Sink>,
}

pub(super) enum Sink {
    Write(Arc<str>),
    Assert(Arc<AssertionIr>),
}

struct Unit {
    reads: Vec<String>,
    write: (Arc<str>, bool),
}

impl Unit {
    fn of(plan: &PolicyPlan, block: usize, len: usize, quiet: bool) -> Result<Self, &'static str> {
        let native = plan.flat(block).native().ok_or("block not native")?;
        let write = match (native, len) {
            (Native::Expression { key, .. }, 1) => (key.clone(), true),
            (Native::Match { ir, .. }, 2) if quiet => (ir.key.clone(), true),
            (Native::Match { .. }, 2) => return Err("match arm values read fields"),
            (Native::Assertion { ir, .. }, 1) => (ir.output.clone(), false),
            _ => return Err("split select and commit"),
        };
        let programs = Pass::programs(native);
        let plain = programs.iter().all(|program| {
            let p = program.program();
            !p.needs_scope()
        });
        if !programs.iter().all(|p| p.program().stable()) {
            return Err("observable draw");
        }
        if !plain {
            return Err("program needs row scope");
        }
        let reads = programs.iter().flat_map(|p| p.program().read_sites());
        Ok(Self {
            reads: reads.flatten().map(str::to_owned).collect(),
            write,
        })
    }
}

impl Fusions {
    fn unit(
        &self,
        plan: &PolicyPlan,
        block: usize,
        len: usize,
        quiet: bool,
    ) -> Result<&Unit, &'static str> {
        let blank = || plan.blocks.rules.iter().map(|_| Default::default());
        let units = self.units.get_or_init(|| blank().collect());
        units[block][len - 1]
            .get_or_init(|| Unit::of(plan, block, len, quiet))
            .as_ref()
            .map_err(|why| *why)
    }

    fn access(&self, plan: &PolicyPlan, block: usize) -> Option<&Access> {
        self.access
            .get_or_init(|| plan.blocks.rules.iter().map(|_| OnceLock::new()).collect())[block]
            .get_or_init(|| Access::of(plan, block))
            .as_ref()
    }

    fn get(&self, plan: &PolicyPlan, blocks: &[usize], member: bool) -> Option<Arc<Fused>> {
        self.groups[usize::from(member)].get_or_build(blocks, || {
            Fused::compile(plan, blocks, member).map(Arc::new)
        })
    }
}

impl Fused {
    fn compile(plan: &PolicyPlan, blocks: &[usize], member: bool) -> Option<Self> {
        let mut entries: Vec<(String, Term)> = Vec::new();
        let mut sinks = Vec::with_capacity(blocks.len());
        for &block in blocks {
            if member && Self::siblings(plan, block) {
                return None;
            }
            let (unit, sink) = Self::entries(plan, block)?;
            entries.extend(unit);
            sinks.push(sink);
        }
        let count = entries.len();
        let program = LaneProgram::compile_fused_terms(entries.into()).ok()?;
        let p = program.program();
        (!p.needs_scope() && p.outputs.len() == count).then_some(Self { program, sinks })
    }

    fn siblings(plan: &PolicyPlan, block: usize) -> bool {
        let Some((_, path, _)) = &plan.flat(block).iteration else {
            return false;
        };
        Pass::block(plan, block).is_some_and(|(programs, _)| {
            programs.any(|program| program.program().reads().any(|key| key == path.as_ref()))
        })
    }

    fn entries(plan: &PolicyPlan, block: usize) -> Option<(Vec<(String, Term)>, Sink)> {
        Some(match plan.flat(block).native()? {
            Native::Expression { key, program } => (
                vec![(key.to_string(), program.single_term()?.clone())],
                Sink::Write(key.clone()),
            ),
            Native::Match { ir, .. } => (
                vec![(
                    ir.key.to_string(),
                    Native::match_term(ir, |index| {
                        let value = &ir.arms[index].value;
                        if value.is_empty() {
                            Term::text("null")
                        } else {
                            Term::Text(value.clone())
                        }
                    })?,
                )],
                Sink::Write(ir.key.clone()),
            ),
            Native::Assertion { ir, .. } => (
                ir.conditions
                    .iter()
                    .map(|c| (String::new(), Term::Text(c.expression.clone())))
                    .collect(),
                Sink::Assert(ir.clone()),
            ),
        })
    }
}

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn events(&mut self, segment: Arc<Segment>, rows: &mut super::Live) -> Arc<Segment> {
        let start = segment.start;
        let mut last = segment;
        let mut chained: Option<Vec<Event>> = None;
        while let End::Branch { block, .. } = &last.end {
            if !self.quiet(*block) {
                break;
            }
            let next = self.plan.child(self.artifact, &last, Arc::from([]));
            chained
                .get_or_insert_with(|| last.events.clone())
                .extend_from_slice(&next.events);
            last = next;
        }
        let chained = chained.map(Arc::new);
        self.step = match &chained {
            Some(events) => super::Step::Chained(start, events.clone()),
            None => super::Step::Segment(last.clone()),
        };
        let head = (chained.is_none()).then(|| last.clone());
        let events: &[Event] = match (&chained, &head) {
            (Some(events), _) => events.as_slice(),
            (None, Some(segment)) => &segment.events,
            (None, None) => &[],
        };
        let mut seen = Some(0);
        self.prune(rows, &mut seen);
        self.walked(events, rows);
        let mut items: smallvec::SmallVec<[Item; 2]> = smallvec::SmallVec::new();
        self.schedule(events, rows, &mut items);
        let mut floors: Option<smallvec::SmallVec<[u32; 8]>> = None;
        for (at, item) in items.iter().enumerate() {
            self.prune(rows, &mut seen);
            if !self.state.failures.is_empty() {
                let floors = floors.get_or_insert_with(|| self.floors(&items));
                self.settle(rows, floors[at]);
            }
            if rows.is_empty() {
                break;
            }
            match item.gate.and_then(|gate| self.gated(gate, rows)) {
                Some(mut gated) => {
                    let mut local = seen;
                    if !gated.is_empty() {
                        self.item(events, item, &mut gated, &mut local);
                    }
                }
                None => self.item(events, item, rows, &mut seen),
            }
        }
        self.prune(rows, &mut seen);
        if !self.state.failures.is_empty() {
            let end = u32::try_from(start.saturating_add(events.len())).unwrap_or(u32::MAX);
            self.settle(rows, end);
        }
        last
    }

    fn floors(&self, items: &[Item]) -> smallvec::SmallVec<[u32; 8]> {
        let mut floors: smallvec::SmallVec<[u32; 8]> = items
            .iter()
            .map(|item| {
                item.units
                    .iter()
                    .map(|span| self.rank(span.block))
                    .min()
                    .unwrap_or(u32::MAX)
            })
            .collect();
        for at in (0..floors.len().saturating_sub(1)).rev() {
            floors[at] = floors[at].min(floors[at + 1]);
        }
        floors
    }

    fn settle(&self, rows: &mut super::Live, floor: u32) {
        rows.retain(|row| self.state.failures.precedes(*row, floor));
    }

    fn prune(&self, rows: &mut super::Live, seen: &mut Option<usize>) {
        if *seen != Some(self.fallback.fell()) {
            rows.retain(|row| !self.fallback.fallen(*row));
            *seen = Some(self.fallback.fell());
        }
    }

    fn item(
        &mut self,
        events: &[Event],
        item: &Item,
        rows: &mut super::Live,
        seen: &mut Option<usize>,
    ) {
        let blocks: smallvec::SmallVec<[usize; 8]> =
            item.units.iter().map(|span| span.block).collect();
        self.counts.laned += item.units.len();
        let census = Census::on().then(|| (Instant::now(), rows.len(), item.domain.is_some()));
        let several = blocks.len() > 1
            || blocks
                .first()
                .is_some_and(|&block| Self::several(self.plan, block));
        let group = match (item.domain, several) {
            (Some(domain), true) => self.regroup(item).and_then(|entity| {
                let fused = self
                    .plan
                    .fusions
                    .get(self.plan, &blocks, domain.is_some())?;
                Some((fused, entity))
            }),
            _ => None,
        };
        match group {
            Some((fused, entity)) => {
                Census::movement("fused block rows", blocks.len() * rows.len(), 0);
                self.fused(&fused, &blocks, entity, rows)
            }
            None => {
                for span in &item.units {
                    for event in &events[span.start..span.start + span.len] {
                        self.prune(rows, seen);
                        if rows.is_empty() {
                            break;
                        }
                        self.event(*event, rows);
                    }
                }
            }
        }
        if let Some((start, count, domain)) = census {
            Census::record(
                format!("policy lane | whole item | domain {domain}"),
                count,
                start.elapsed().as_nanos(),
            );
        }
    }

    fn traceable(&self, block: usize) -> bool {
        self.trace.is_none()
            || matches!(
                self.plan.rule(block).kind,
                BlockKind::Expression(_) | BlockKind::Assertion(_)
            )
    }

    fn several(plan: &PolicyPlan, block: usize) -> bool {
        matches!(plan.flat(block).native(), Some(Native::Assertion { conditions, .. }) if conditions.len() > 1)
    }

    fn regroup(&self, item: &Item) -> Option<Option<usize>> {
        let mut entity = None;
        for span in &item.units {
            let (found, _) = self.refused(span.block, span.len).ok()?;
            if entity.is_some_and(|e| e != found) {
                return None;
            }
            entity = Some(found);
        }
        entity
    }

    fn schedule(
        &self,
        events: &[Event],
        rows: &[usize],
        items: &mut smallvec::SmallVec<[Item<'s>; 2]>,
    ) {
        let mut at = 0;
        while at < events.len() {
            let (block, len) = match events[at..] {
                [Event::Select(a), Event::Commit(b), ..] if a == b => (a, 2),
                [Event::Select(b), ..] | [Event::Commit(b), ..] => (b, 1),
                [] => break,
            };
            let unit = match !rows.is_empty() && self.traceable(block) {
                true => self.unit(block, len, rows),
                false => None,
            };
            let merged = unit.is_some_and(|(entity, unit)| {
                let span = Span {
                    block,
                    start: at,
                    len,
                };
                self.merge(items, span, entity, unit)
            });
            if !merged {
                let mut written = Writes::default();
                if let Some((_, unit)) = unit {
                    written.push(&unit.write);
                }
                items.push(Item {
                    units: smallvec::smallvec![Span {
                        block,
                        start: at,
                        len,
                    }],
                    gate: self.plan.gate(block),
                    domain: unit.map(|(entity, _)| entity),
                    written,
                });
            }
            at += len;
        }
    }

    fn merge(
        &self,
        items: &mut [Item<'s>],
        entry: Span,
        entity: Option<usize>,
        unit: &'s Unit,
    ) -> bool {
        let Some(target) = items.iter().rposition(|item| {
            item.domain == Some(entity) && item.gate == self.plan.gate(entry.block)
        }) else {
            return false;
        };
        let effects = |block: usize| self.plan.fusions.access(self.plan, block);
        if target + 1 < items.len() {
            #[cfg(test)]
            if crate::compiled::controls::Controls::get().adjacent_only {
                return false;
            }
            let Some(own) = effects(entry.block).filter(|_| self.trace.is_none()) else {
                return false;
            };
            let free = items[target + 1..]
                .iter()
                .flat_map(|item| item.units.iter())
                .all(|other| effects(other.block).is_some_and(|theirs| own.commute(theirs)));
            if !free {
                return false;
            }
        }
        let item = &mut items[target];
        let blocked = unit
            .reads
            .iter()
            .any(|key| match item.written.related(key) {
                None => false,
                // Member writes may be discarded for null items or non-object
                // parents. Only direct fields of present items can be forwarded.
                Some(Write::Exact(true)) => entity.is_some_and(|at| {
                    self.sheet.entities[at].items.is_some()
                        || key
                            .split_once('.')
                            .is_some_and(|(_, field)| field.contains('.'))
                }),
                Some(Write::Exact(false) | Write::Nested) => true,
            });
        let nested = item.written.related(&unit.write.0) == Some(Write::Nested);
        if blocked || nested {
            return false;
        }
        item.units.push(entry);
        item.written.push(&unit.write);
        true
    }

    fn unit(&self, block: usize, len: usize, rows: &[usize]) -> Option<(Option<usize>, &'s Unit)> {
        match self.refused(block, len) {
            Ok(unit) => Some(unit),
            Err(why) => {
                if Census::on() {
                    Census::record(format!("policy unit refused | {why}"), rows.len(), 0);
                }
                None
            }
        }
    }

    fn refused(&self, block: usize, len: usize) -> Result<(Option<usize>, &'s Unit), &'static str> {
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().separate_blocks {
            return Err("test: no fusion");
        }
        let plan = self.plan;
        let unit = plan.fusions.unit(plan, block, len, self.quiet(block))?;
        if self.owners[block].is_some() {
            let at = self.entity_of(block).ok_or("member block without entity")?;
            return match self.supported(at, block) && !self.sequential(at, block) {
                true => Ok((Some(at), unit)),
                false => Err("member block unsupported"),
            };
        }
        // Forwarding the computed register bypasses the commit. A
        // non-record parent can reject a dotted write for just some rows.
        if self.sheet.conditional(&unit.write.0) {
            return Err("conditional parent");
        }
        let clear = !self
            .sheet
            .entities
            .iter()
            .any(|e| e.active && Sheet::related(&unit.write.0, &e.path).is_some());
        match clear {
            true => Ok((None, unit)),
            false => Err("writes into a list entity"),
        }
    }

    fn conjunction(ir: &AssertionIr) -> bool {
        let last = ir.conditions.len().saturating_sub(1);
        !ir.conditions.is_empty()
            && ir.conditions.iter().enumerate().all(|(at, c)| {
                c.depth == 0 && (at == last || Operator::of(&c.operator) == Operator::And)
            })
    }

    fn fused(&mut self, fused: &Fused, blocks: &[usize], entity: Option<usize>, rows: &[usize]) {
        match entity {
            None => {
                let (leaves, failed) = self.run_outs(&fused.program, rows);
                let pending = self.staged(blocks, rows);
                self.sink(&fused.sinks, blocks, leaves, None, rows);
                self.diagnosed(pending);
                self.fail(rows, &failed);
            }
            Some(at) => {
                let (kids, parents) = self.kids(at, rows);
                let (leaves, failed) = self.member_outs(at, &fused.program, &kids, &parents);
                let pending = self.member_staged(blocks, &parents);
                self.sink(&fused.sinks, blocks, leaves, Some((at, &kids)), rows);
                self.member_diagnosed(at, pending, &kids, &parents);
                self.member_fail(&parents, &failed);
            }
        }
    }

    pub(super) fn sink(
        &mut self,
        sinks: &[Sink],
        blocks: &[usize],
        leaves: impl IntoIterator<Item = Leaf<'a>>,
        member: Option<(usize, &Rc<[usize]>)>,
        rows: &[usize],
    ) {
        let count = member.map_or(rows.len(), |(_, kids)| kids.len());
        let traced = self.trace.is_some();
        let mut leaves = leaves.into_iter();
        for (at, sink) in sinks.iter().enumerate() {
            if let Some(&block) = blocks.get(at).filter(|_| traced) {
                self.recorded(Event::Commit(block), rows);
            }
            let leaf = match sink {
                Sink::Write(_) => leaves.next().unwrap_or_else(|| Leaf::nulls(count)),
                Sink::Assert(ir) if !traced && member.is_none() && Self::conjunction(ir) => {
                    let mut bits = Bits::ones(count);
                    for leaf in leaves.by_ref().take(ir.conditions.len()) {
                        bits.iter_mut()
                            .zip(leaf.truths(count))
                            .for_each(|(b, t)| *b &= t);
                    }
                    Leaf::typed(Array::parts(Store::Bool(bits), None, count))
                }
                Sink::Assert(ir) => {
                    let truths: Vec<Vec<u64>> = leaves
                        .by_ref()
                        .take(ir.conditions.len())
                        .map(|leaf| leaf.truths(count))
                        .collect();
                    match member {
                        None => self.tested(&truths, rows, None),
                        Some((entity, kids)) => self.tested(&truths, kids, Some(entity)),
                    }
                    let bits = Self::folded(ir, &truths, count);
                    Leaf::typed(Array::parts(Store::Bool(bits), None, count))
                }
            };
            let key = match sink {
                Sink::Write(key) => key,
                Sink::Assert(ir) => &ir.output,
            };
            match member {
                None => self.write(key, leaf, rows),
                Some((at, kids)) => self.member_write(at, key, leaf, kids),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_groups_preserve_ancestor_and_unreadable_write_barriers() {
        let fields: Vec<_> = (0..48)
            .map(|i| (Arc::<str>::from(format!("client.f{i}.score")), true))
            .collect();
        let blocked = (fields[3].0.clone(), false);
        let mut writes = Writes::default();
        for (i, field) in fields.iter().enumerate() {
            writes.push(field);
            if i == 3 {
                writes.push(&blocked);
            }
            if i >= 3 {
                assert!(matches!(
                    writes.related("client.f3.score"),
                    Some(Write::Exact(false))
                ));
                assert!(matches!(
                    writes.related("client.f3.score.new"),
                    Some(Write::Nested)
                ));
                assert!(matches!(writes.related("client.f3"), Some(Write::Nested)));
                assert!(matches!(writes.related("client"), Some(Write::Nested)));
                assert!(matches!(
                    writes.related("client.f1.score"),
                    Some(Write::Exact(true))
                ));
                assert!(writes.related("client.f1.scores").is_none());
                assert!(writes.related("client.f1.other").is_none());
            }
        }
    }
}
