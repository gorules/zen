use super::access::Access;
use super::lane::Inputs;
use super::{Pass, Sheet, Stage};
use crate::compiled::census::Census;
use crate::compiled::core::special::Shared;
use crate::compiled::leaf::{Array, Bits, Leaf, Store};
use crate::compiled::policy::blocks::Operator;
use crate::compiled::policy::schedule::Segment;
use crate::compiled::policy::{Native, PolicyPlan};
use crate::compiled::vm::{Code, Inst};
use crate::policy::blocks::{AssertionIr, BlockKind};
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use zen_expression::lane::{LaneProgram, Region};

type Lanes = Shared<Vec<usize>, Option<Arc<Fused>>>;

#[derive(Default)]
pub(crate) struct Fusions {
    // Member fusion has additional sibling-read restrictions.
    groups: [Lanes; 2],
    bindings: OnceLock<Box<[Option<Inputs>]>>,
    access: OnceLock<Box<[OnceLock<Option<Access>>]>>,
    units: OnceLock<Box<[[OnceLock<Result<Unit, &'static str>>; 2]]>>,
}

// This is the specialization key. Active entity indices and null item
// semantics belong to the execution layout, never to the policy source.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Pattern {
    domain: Option<Option<usize>>,
    nullable: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Span {
    block: usize,
    start: usize,
    publish: Option<usize>,
}

impl Span {
    fn len(self) -> usize {
        1 + usize::from(self.publish.is_some())
    }
}

pub(in crate::compiled::policy) struct Templates {
    spans: Box<[Span]>,
    programs: [Shared<Vec<Pattern>, Arc<Body>>; 2],
}

impl Templates {
    /// Selection and publication can be fused only if the writer does
    /// not suspend for another policy. Record that fact once at link time.
    pub(in crate::compiled::policy) fn link(ops: &[Inst]) -> Self {
        let mut spans = Vec::<Span>::new();
        for (pc, &inst) in ops.iter().enumerate() {
            let block = match inst {
                Inst::Enter(_) | Inst::Leave(_) => continue,
                Inst::Compute(b)
                | Inst::Assert(b)
                | Inst::Match(b)
                | Inst::Commit(b)
                | Inst::Lookup(b)
                | Inst::Write(b) => b as usize,
                _ => unreachable!("unlowered policy opcode"),
            };
            if matches!(inst, Inst::Commit(_) | Inst::Write(_)) {
                if let Some(prev) = spans.last_mut().filter(|p| p.block == block) {
                    prev.publish = Some(pc);
                    continue;
                }
            }
            spans.push(Span {
                block,
                start: pc,
                publish: None,
            });
        }
        Self {
            spans: spans.into(),
            programs: Default::default(),
        }
    }
}

pub(super) struct Body {
    pub code: Code,
    pub groups: Box<[Group]>,
    pub floors: Box<[u32]>,
}

pub(super) struct Group {
    pub blocks: Box<[usize]>,
    pub program: Arc<Fused>,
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
    inputs: Option<Inputs>,
    pub sinks: Vec<Sink>,
    sites: Box<[Stage]>,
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
    fn of(plan: &PolicyPlan, block: usize, len: usize) -> Result<Self, &'static str> {
        let native = plan.flat(block).native().ok_or("block not native")?;
        let write = match (native, len) {
            (Native::Expression { key, .. }, 1) => (key.clone(), true),
            (Native::Match { ir, .. }, 2) => (ir.key.clone(), true),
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
    fn unit(&self, plan: &PolicyPlan, block: usize, len: usize) -> Result<&Unit, &'static str> {
        let blank = || plan.blocks.rules.iter().map(|_| Default::default());
        let units = self.units.get_or_init(|| blank().collect());
        units[block][len - 1]
            .get_or_init(|| Unit::of(plan, block, len))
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
        let mut region = Region::default();
        let mut sinks = Vec::with_capacity(blocks.len());
        // Output stages retain their ordinary indices. Fallible arm
        // fragments have extra sites so a failure never needs a replay.
        let mut sites = Vec::with_capacity(blocks.len());
        for &block in blocks {
            match plan.flat(block).native()? {
                Native::Expression { .. } => sites.push(Stage::Expression(block)),
                Native::Assertion { conditions, .. } => {
                    sites.extend((0..conditions.len()).map(|at| Stage::Condition(block, at)))
                }
                Native::Match { .. } => sites.push(Stage::Test(block, 0)),
            }
        }
        let count = sites.len();
        for &block in blocks {
            if member && Self::siblings(plan, block) {
                return None;
            }
            let sink = match plan.flat(block).native()? {
                Native::Expression { key, program } => {
                    region.embed(key, program, 0, Vec::new());
                    Sink::Write(key.clone())
                }
                Native::Match {
                    ir,
                    conditions,
                    values,
                    ..
                } => {
                    region.choice(&ir.key, sites.len(), conditions, values)?;
                    for arm in 0..conditions.len() {
                        sites.extend([Stage::Test(block, arm), Stage::Value(block, arm)]);
                    }
                    Sink::Write(ir.key.clone())
                }
                Native::Assertion { ir, conditions } => {
                    for condition in conditions {
                        region.embed("", condition, 0, Vec::new());
                    }
                    Sink::Assert(ir.clone())
                }
            };
            sinks.push(sink);
        }
        let program = region.commits().ok()?;
        let inputs = (!member).then(|| Inputs::compile(&program)).flatten();
        let p = program.program();
        (!p.needs_scope() && p.outputs.len() == count).then_some(Self {
            program,
            inputs,
            sinks,
            sites: sites.into(),
        })
    }

    fn siblings(plan: &PolicyPlan, block: usize) -> bool {
        let Some((_, path, _)) = &plan.flat(block).iteration else {
            return false;
        };
        Pass::block(plan, block).is_some_and(|(programs, _)| {
            programs.any(|program| program.program().reads().any(|key| key == path.as_ref()))
        })
    }
}

impl<'s, 'a> Pass<'s, 'a> {
    fn traceable(&self, block: usize) -> bool {
        self.trace.is_none()
            || matches!(
                self.plan.rule(block).kind,
                BlockKind::Expression(_) | BlockKind::Assertion(_)
            )
    }

    fn several(plan: &PolicyPlan, block: usize) -> bool {
        match plan.flat(block).native() {
            Some(Native::Assertion { conditions, .. }) => conditions.len() > 1,
            // A complete select/commit pair is itself a region. Without a
            // branch between them the selected arm never needs storage.
            Some(Native::Match { .. }) => true,
            _ => false,
        }
    }

    pub(super) fn bindings(&self, block: usize) -> Option<&'s Inputs> {
        let plan = self.plan;
        plan.fusions.bindings.get_or_init(|| {
            plan.flats()
                .map(|flat| {
                    let Native::Expression { program, .. } = flat.native()? else {
                        return None;
                    };
                    (!program.program().needs_scope() && program.program().stable())
                        .then(|| Inputs::compile(program))
                        .flatten()
                })
                .collect()
        })[block]
            .as_ref()
    }

    /// The entry layout binds one physical instruction per operation.
    /// A successful fusion replaces all its inputs in that instruction
    /// stream. There is no interpreter for the unoptimized groups.
    pub(super) fn instructions(&self, segment: &Segment, rows: &[usize]) -> Arc<Body> {
        let mut layout = smallvec::SmallVec::<[Pattern; 12]>::new();
        for &span in &segment.templates.spans {
            let domain = if !rows.is_empty() && self.traceable(span.block) {
                self.unit(span.block, span.len(), rows)
                    .map(|(entity, _)| entity)
            } else {
                None
            };
            let nullable = domain
                .flatten()
                .is_some_and(|id| self.sheet.entities[id].items.is_some());
            layout.push(Pattern { domain, nullable });
        }
        #[cfg(test)]
        if crate::compiled::controls::Controls::get().adjacent_only {
            return self.lower(segment, &layout);
        }
        segment.templates.programs[usize::from(self.trace.is_some())]
            .get_or_build(layout.as_slice(), || self.lower(segment, &layout))
    }

    fn lower(&self, segment: &Segment, layout: &[Pattern]) -> Arc<Body> {
        let mut items = smallvec::SmallVec::<[Item<'s>; 2]>::new();
        for (&span, &Pattern { domain, .. }) in segment.templates.spans.iter().zip(layout) {
            let block = span.block;
            let unit = domain.and_then(|entity| {
                let unit = self.plan.fusions.unit(self.plan, block, span.len()).ok()?;
                Some((entity, unit))
            });
            let merged =
                unit.is_some_and(|(entity, unit)| self.merge(&mut items, span, entity, unit));
            if !merged {
                let mut written = Writes::default();
                if let Some((_, unit)) = unit {
                    written.push(&unit.write);
                }
                items.push(Item {
                    units: smallvec::smallvec![span],
                    gate: self.plan.gate(block),
                    domain: unit.map(|(entity, _)| entity),
                    written,
                });
            }
        }
        let mut ops = Vec::new();
        let mut floors = Vec::new();
        let mut groups = Vec::new();
        let source = segment.code.instructions();
        let mut emit = |op: Inst, block: usize, rank: u32| {
            if self.owners[block].is_some() || self.plan.gate(block).is_some() {
                let id = block as u32;
                ops.extend([Inst::Enter(id), op, Inst::Leave(id)]);
                floors.extend([rank; 3]);
            } else {
                ops.push(op);
                floors.push(rank);
            }
        };
        for item in items {
            let first = item.units[0].block;
            if let Some(domain) = item
                .domain
                .filter(|_| item.units.len() > 1 || Self::several(self.plan, first))
            {
                let blocks: Box<[usize]> = item.units.iter().map(|span| span.block).collect();
                if let Some(program) = self.plan.fusions.get(self.plan, &blocks, domain.is_some()) {
                    let rank = blocks
                        .iter()
                        .map(|&b| segment.rank(b))
                        .min()
                        .expect("nonempty fusion group");
                    emit(Inst::Fused(groups.len() as u32), first, rank);
                    groups.push(Group { blocks, program });
                    continue;
                }
            }
            for span in item.units {
                let rank = segment.rank(span.block);
                emit(source[span.start], span.block, rank);
                if let Some(pc) = span.publish {
                    emit(source[pc], span.block, rank);
                }
            }
        }
        floors.push(segment.end_rank);
        for at in (0..floors.len() - 1).rev() {
            floors[at] = floors[at].min(floors[at + 1]);
        }
        Arc::new(Body {
            code: Code::new(ops, segment.code.exit(), &[]),
            floors: floors.into(),
            groups: groups.into(),
        })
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
        let unit = plan.fusions.unit(plan, block, len)?;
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

    pub(super) fn run_region(
        &mut self,
        fused: &Fused,
        blocks: &[usize],
        units: Option<&super::Units>,
        rows: &[usize],
    ) {
        match units {
            None => {
                let (leaves, failed) = fused
                    .inputs
                    .as_ref()
                    .and_then(|inputs| self.run_direct(&fused.program, inputs, rows))
                    .unwrap_or_else(|| self.run_outs(&fused.program, rows));
                self.staged(&fused.sites, rows);
                self.sink(&fused.sinks, blocks, leaves, None, rows);
                self.fail(rows, &failed);
            }
            Some(units) => {
                let at = units.member.expect("entered member region");
                let (kids, parents) = (&units.units, &units.owners);
                Census::movement("policy map", kids.len(), 0);
                let (leaves, failed) = self.member_outs(at, &fused.program, kids, parents);
                self.staged(&fused.sites, parents);
                self.sink(&fused.sinks, blocks, leaves, Some((at, kids)), rows);
                self.member_fail(parents, &failed);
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
                self.recorded(Some(block), rows);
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
