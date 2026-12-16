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
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;
use zen_expression::lane::{LaneProgram, Term};
use zen_types::path::DotPath;

type Lanes = Shared<Vec<usize>, Option<Arc<Fused>>>;

#[derive(Default)]
pub(crate) struct Fusions {
    // Member fusion has additional sibling-read restrictions.
    groups: [Lanes; 2],
    effects: RwLock<ahash::HashMap<usize, Option<Arc<Effects>>>>,
    units: OnceLock<Box<[[OnceLock<Result<Unit, &'static str>>; 2]]>>,
}

pub(crate) struct Effects {
    reads: Vec<Arc<str>>,
    writes: Vec<Arc<str>>,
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
    written: smallvec::SmallVec<[&'p (Arc<str>, bool); 2]>,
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

    fn effects(&self, plan: &PolicyPlan, block: usize) -> Option<Arc<Effects>> {
        if let Some(found) = self
            .effects
            .read()
            .ok()
            .and_then(|cache| cache.get(&block).cloned())
        {
            return found;
        }
        let built = Effects::of(plan, block).map(Arc::new);
        if let Ok(mut cache) = self.effects.write() {
            cache.insert(block, built.clone());
        }
        built
    }

    fn get(&self, plan: &PolicyPlan, blocks: &[usize], member: bool) -> Option<Arc<Fused>> {
        self.groups[usize::from(member)].get_or_build(blocks, || {
            Fused::compile(plan, blocks, member).map(Arc::new)
        })
    }
}

impl Effects {
    // Member paths live under the collection. An owner link leaves that
    // collection and points at its parent. Unknown bindings block reordering.
    fn resolve(key: &str, iteration: Option<&super::super::Iteration>) -> Option<Arc<str>> {
        let Some((name, path, owner)) = iteration else {
            return Some(Arc::from(key));
        };
        if key == name.as_ref() {
            return owner.is_none().then(|| path.clone());
        }
        let Some(relative) = DotPath::tail(key, name) else {
            return Some(Arc::from(key));
        };
        if let Some(owner) = owner {
            let (parent, _) = path.rsplit_once('.')?;
            if parent != owner.as_ref() {
                return None;
            }
            if relative == owner.as_ref() {
                return Some(Arc::from(parent));
            }
            if let Some(rest) = DotPath::tail(relative, owner) {
                return Some(Arc::from(format!("{parent}.{rest}")));
            }
        }
        Some(Arc::from(format!("{path}.{relative}")))
    }

    fn of(plan: &PolicyPlan, block: usize) -> Option<Self> {
        let (programs, _) = Pass::block(plan, block)?;
        let rule = &plan.rule(block);
        let iteration = plan.flat(block).iteration.as_ref();
        let map = |key: &str| Self::resolve(key, iteration);
        let mut reads: Vec<Arc<str>> = Vec::new();
        for program in programs.list() {
            let p = program.program();
            if p.needs_scope() || !p.stable() {
                return None;
            }
            let mut keys: Vec<&str> = p.reads().collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                if key.starts_with('$') || key.contains('[') {
                    return None;
                }
                match iteration
                    .is_none()
                    .then(|| p.source_items(key))
                    .flatten()
                    .filter(|items| !items.fields.is_empty())
                {
                    Some(items) => reads.extend(
                        items
                            .fields
                            .iter()
                            .map(|field| Arc::from(format!("{key}.{field}"))),
                    ),
                    None => reads.push(map(key)?),
                }
            }
        }
        let mut writes: Vec<Arc<str>> = rule
            .kind
            .write_sites()
            .into_iter()
            .map(|site| map(&site.path))
            .collect::<Option<_>>()?;
        let linked: Vec<Arc<str>> = writes
            .iter()
            .flat_map(|write| {
                plan.links.iter().filter_map(move |(target, path)| {
                    match write.as_ref() == target.as_ref() {
                        true => Some(path.clone()),
                        false => DotPath::tail(write, target)
                            .map(|rest| Arc::from(format!("{path}.{rest}"))),
                    }
                })
            })
            .collect();
        writes.extend(linked);
        Some(Self { reads, writes })
    }

    fn commute(&self, other: &Effects) -> bool {
        let clash = |xs: &[Arc<str>], ys: &[Arc<str>]| {
            xs.iter()
                .any(|x| ys.iter().any(|y| Sheet::related(x, y).is_some()))
        };
        !clash(&self.writes, &other.reads)
            && !clash(&self.writes, &other.writes)
            && !clash(&other.writes, &self.reads)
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
                items.push(Item {
                    units: smallvec::smallvec![Span {
                        block,
                        start: at,
                        len,
                    }],
                    gate: self.plan.gate(block),
                    domain: unit.map(|(entity, _)| entity),
                    written: unit
                        .map(|(_, unit)| smallvec::smallvec![&unit.write])
                        .unwrap_or_default(),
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
        let effects = |block: usize| self.plan.fusions.effects(self.plan, block);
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
                .all(|other| effects(other.block).is_some_and(|theirs| own.commute(&theirs)));
            if !free {
                return false;
            }
        }
        let item = &mut items[target];
        let blocked = unit.reads.iter().any(|key| {
            item.written
                .iter()
                .any(|(w, readable)| match Sheet::related(key, w) {
                    None => false,
                    Some(Ordering::Equal | Ordering::Greater) => !readable,
                    Some(Ordering::Less) => true,
                })
        });
        let nested = item.written.iter().any(|(w, _)| {
            matches!(
                Sheet::related(&unit.write.0, w),
                Some(Ordering::Less | Ordering::Greater)
            )
        });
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
                        None => self.tested(&truths, rows),
                        Some((_, kids)) => self.tested(&truths, kids),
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
    use super::Effects;

    #[test]
    fn a_member_read_through_its_owner_depends_on_the_owner_write() {
        let iteration = ("line".into(), "order.lines".into(), Some("order".into()));
        let read = |key| Effects::resolve(key, Some(&iteration)).unwrap();
        assert_eq!(read("line.quantity").as_ref(), "order.lines.quantity");
        assert_eq!(read("line.order").as_ref(), "order");
        assert_eq!(read("line.orderly").as_ref(), "order.lines.orderly");
        assert!(Effects::resolve("line", Some(&iteration)).is_none());
        let reader = Effects {
            reads: vec![read("line.order.discount.rate")],
            writes: vec![read("line.amount")],
        };
        let writer = Effects {
            reads: Vec::new(),
            writes: vec!["order.discount".into()],
        };
        assert!(!reader.commute(&writer));
        assert!(!writer.commute(&reader));
    }
}
