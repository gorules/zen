use super::{Pass, Sheet};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Array, Bits, Leaf, Store};
use crate::compiled::policy::blocks::Operator;
use crate::compiled::policy::schedule::{End, Event, Segment};
use crate::compiled::policy::{Native, PolicyPlan};
use crate::compiled::table::TableIr;
use crate::policy::blocks::{AssertionIr, BlockKind, DecisionTableIr, MatchIr};
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use zen_expression::lane::{Fusion, LaneProgram};
use zen_types::path::DotPath;

type Lanes = ahash::HashMap<Vec<usize>, Option<Arc<Fused>>>;

#[derive(Default)]
pub(crate) struct Fusions {
    groups: RwLock<Lanes>,
    effects: RwLock<ahash::HashMap<usize, Option<Arc<Effects>>>>,
    tables: RwLock<ahash::HashMap<usize, bool>>,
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

struct Item {
    units: smallvec::SmallVec<[Span; 2]>,
    gate: Option<usize>,
    domain: Option<Option<usize>>,
    written: smallvec::SmallVec<[(Arc<str>, bool); 2]>,
}

pub(crate) struct Fused {
    pub program: LaneProgram,
    pub sinks: Vec<Sink>,
}

pub(super) enum Sink {
    Write(Arc<str>),
    Assert(Arc<AssertionIr>),
}

struct Unit<'p> {
    entity: Option<usize>,
    programs: smallvec::SmallVec<[&'p LaneProgram; 4]>,
    writes: smallvec::SmallVec<[(Arc<str>, bool); 2]>,
}

impl Fusions {
    fn table(&self, block: usize, ir: &DecisionTableIr) -> bool {
        if let Some(found) = self
            .tables
            .read()
            .ok()
            .and_then(|cache| cache.get(&block).copied())
        {
            return found;
        }
        let found = TableIr::policy(ir).scalar();
        if let Ok(mut cache) = self.tables.write() {
            cache.insert(block, found);
        }
        found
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
        if let Some(found) = self
            .groups
            .read()
            .ok()
            .and_then(|cache| cache.get(blocks).cloned())
        {
            return found;
        }
        let built = Fused::compile(plan, blocks, member).map(Arc::new);
        match self.groups.write() {
            Ok(mut cache) => cache.entry(blocks.to_vec()).or_insert(built).clone(),
            Err(_) => built,
        }
    }
}

impl Effects {
    fn of(plan: &PolicyPlan, block: usize) -> Option<Self> {
        let (programs, _) = Pass::block(plan, block)?;
        let rule = &plan.rule(block);
        let iteration = plan.flat(block).iteration.clone();
        if let Some((_, path, Some(owner))) = &iteration {
            if path.split('.').next() != Some(owner.as_ref()) {
                return None;
            }
        }
        let alias = iteration.map(|(name, path, _)| (name, path));
        let map = |key: &str| -> Arc<str> {
            match &alias {
                Some((name, path)) if key == name.as_ref() => path.clone(),
                Some((name, path)) => match DotPath::tail(key, name) {
                    Some(rest) => Arc::from(format!("{path}.{rest}")),
                    None => Arc::from(key),
                },
                None => Arc::from(key),
            }
        };
        let mut reads: Vec<Arc<str>> = Vec::new();
        for program in programs.list() {
            let p = program.program();
            if p.writes_env || p.chain || p.opaque() || p.rows {
                return None;
            }
            let mut keys: Vec<&str> = p.site_keys.iter().flatten().map(String::as_str).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                if key.starts_with('$') || key.contains('[') {
                    return None;
                }
                match alias
                    .is_none()
                    .then(|| p.source_fields(key))
                    .flatten()
                    .filter(|fields| !fields.is_empty())
                {
                    Some(fields) => reads.extend(
                        fields
                            .iter()
                            .map(|field| Arc::from(format!("{key}.{field}"))),
                    ),
                    None => reads.push(map(key)),
                }
            }
        }
        let mut writes: Vec<Arc<str>> = rule
            .kind
            .write_sites()
            .into_iter()
            .map(|site| map(&site.path))
            .collect();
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
        let mut entries: Vec<Fusion> = Vec::new();
        let mut sinks = Vec::with_capacity(blocks.len());
        for &block in blocks {
            if member && plan.flat(block).table.is_some() {
                return None;
            }
            if member && Self::siblings(plan, block) {
                return None;
            }
            let (unit, sunk) = Self::entries(plan, block, member)?;
            entries.extend(unit);
            sinks.extend(sunk);
        }
        Self::build(&entries, sinks)
    }

    fn build(entries: &[Fusion], sinks: Vec<Sink>) -> Option<Self> {
        let outputs = entries
            .iter()
            .filter(|entry| !matches!(entry, Fusion::Hidden { .. }))
            .count();
        let program = LaneProgram::compile_fused(entries).ok()?;
        let p = program.program();
        (!(p.writes_env || p.chain || p.opaque() || p.rows) && p.outputs.len() == outputs)
            .then_some(Self { program, sinks })
    }

    fn siblings(plan: &PolicyPlan, block: usize) -> bool {
        let Some((_, path, _)) = &plan.flat(block).iteration else {
            return false;
        };
        Pass::block(plan, block).is_some_and(|(programs, _)| {
            programs.any(|program| {
                program
                    .program()
                    .site_keys
                    .iter()
                    .flatten()
                    .any(|key| *key == **path)
            })
        })
    }

    pub(super) fn entries(
        plan: &PolicyPlan,
        block: usize,
        member: bool,
    ) -> Option<(Vec<Fusion>, Vec<Sink>)> {
        let mut entries: Vec<Fusion> = Vec::new();
        let mut sinks = Vec::new();
        if let BlockKind::DecisionTable(ir) = &plan.rule(block).kind {
            let (hidden, tables) = Self::table(ir, block)?;
            entries.extend(hidden);
            for entry in tables {
                if let Fusion::Rules { key, .. } = &entry {
                    sinks.push(Sink::Write(Arc::from(key.as_str())));
                }
                entries.push(entry);
            }
            return Some((entries, sinks));
        }
        let native = match member {
            true => Pass::native(plan, block)?,
            false => plan.flat(block).native()?,
        };
        match native {
            Native::Expression { key, program } => {
                entries.push(Fusion::Output {
                    key: key.to_string(),
                    source: program.source()?.to_string(),
                });
                sinks.push(Sink::Write(key.clone()));
            }
            Native::Match { ir, .. } => {
                entries.push(Fusion::Output {
                    key: ir.key.to_string(),
                    source: Self::ternary(ir),
                });
                sinks.push(Sink::Write(ir.key.clone()));
            }
            Native::Assertion { ir, .. } => {
                entries.extend(ir.conditions.iter().map(|c| Fusion::Output {
                    key: String::new(),
                    source: c.expression.to_string(),
                }));
                sinks.push(Sink::Assert(ir.clone()));
            }
        }
        Some((entries, sinks))
    }

    fn fusable(ir: &DecisionTableIr) -> bool {
        TableIr::policy(ir).filled()
    }

    fn table(ir: &DecisionTableIr, block: usize) -> Option<(Vec<Fusion>, Vec<Fusion>)> {
        if !Self::fusable(ir) {
            return None;
        }
        let mut hidden = Vec::new();
        let mut fields: Vec<(String, &Arc<str>)> = Vec::new();
        for (index, input) in ir.inputs.iter().enumerate() {
            if ir
                .rules
                .iter()
                .all(|rule| rule.get(&input.id).is_none_or(|c| c.is_empty()))
            {
                continue;
            }
            let source = input.field.as_deref()?;
            let plain = source.split('.').all(|segment| {
                let mut chars = segment.chars();
                chars
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            let key = match plain {
                true => source.to_string(),
                false => {
                    let key = format!("__fuse{block}_{index}");
                    hidden.push(Fusion::Hidden {
                        key: key.clone(),
                        source: source.to_string(),
                    });
                    key
                }
            };
            fields.push((key, &input.id));
        }
        let outputs = ir
            .outputs
            .iter()
            .filter(|o| !o.field.is_empty())
            .map(|output| {
                let rules = ir
                    .rules
                    .iter()
                    .map(|rule| {
                        let cells = fields
                            .iter()
                            .filter_map(|(key, id)| {
                                rule.get(*id)
                                    .filter(|c| !c.is_empty())
                                    .map(|c| (key.clone(), c.to_string()))
                            })
                            .collect();
                        (
                            cells,
                            rule.get(&output.id)
                                .map(|c| c.to_string())
                                .unwrap_or_default(),
                        )
                    })
                    .collect();
                Fusion::Rules {
                    key: output.field.to_string(),
                    rules,
                }
            })
            .collect();
        Some((hidden, outputs))
    }

    fn ternary(ir: &MatchIr) -> String {
        let mut source = String::new();
        let mut open = 0usize;
        let mut tail = String::from("null");
        for arm in &ir.arms {
            let value = match arm.value.is_empty() {
                true => String::from("null"),
                false => format!("({})", arm.value),
            };
            if arm.condition.is_empty() {
                tail = value;
                break;
            }
            source.push_str(&format!("(({}) == true) ? {value} : (", arm.condition));
            open += 1;
        }
        source.push_str(&tail);
        source.push_str(&")".repeat(open));
        source
    }
}

impl<'s, 'a> Pass<'s, 'a> {
    pub(super) fn events(&mut self, segment: Arc<Segment>, rows: &mut super::Live) -> Arc<Segment> {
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
        let head = (chained.is_none()).then(|| last.clone());
        let events: &[Event] = match (&chained, &head) {
            (Some(events), _) => events,
            (None, Some(segment)) => &segment.events,
            (None, None) => &[],
        };
        let mut seen = Some(0);
        self.prune(rows, &mut seen);
        let mut items: smallvec::SmallVec<[Item; 2]> = smallvec::SmallVec::new();
        self.schedule(events, rows, &mut items);
        self.trust(&items);
        for item in &items {
            self.prune(rows, &mut seen);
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
        last
    }

    fn trust(&mut self, items: &[Item]) {
        let blocks = self.plan.blocks.rules.len();
        if self.trusted.len() != blocks {
            self.trusted = vec![false; blocks];
        }
        if self.starts.len() != blocks {
            self.starts = vec![(usize::MAX, usize::MAX); blocks];
        }
        self.segment += 1;
        let spans = || items.iter().flat_map(|item| item.units.iter());
        spans().for_each(|span| self.trusted[span.block] = true);
        let segment = self.segment;
        spans().for_each(|span| {
            let at = &mut self.starts[span.block];
            *at = match at.0 == segment {
                true => (segment, at.1.min(span.start)),
                false => (segment, span.start),
            };
        });
        let mut floor = usize::MAX;
        for item in items.iter().rev() {
            for span in &item.units {
                self.trusted[span.block] &= span.start < floor;
            }
            floor = item
                .units
                .iter()
                .map(|span| span.start)
                .fold(floor, usize::min);
        }
    }

    pub(super) fn trusts(&self, block: usize) -> bool {
        self.trusted.get(block).copied().unwrap_or(false)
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
            || blocks.first().is_some_and(|&block| {
                Self::several(self.plan, block, item.domain.flatten().is_some())
            });
        let group = match (item.domain, several) {
            (Some(domain), true) => self.regroup(item, rows).and_then(|entity| {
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
                self.ordered = blocks.first().is_some_and(|&block| self.trusts(block));
                self.fused(&fused, &blocks, entity, rows)
            }
            None => {
                for span in &item.units {
                    self.ordered = self.trusts(span.block);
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

    fn several(plan: &PolicyPlan, block: usize, member: bool) -> bool {
        let native = match member {
            true => Pass::native(plan, block),
            false => plan.flat(block).native(),
        };
        matches!(native, Some(Native::Assertion { conditions, .. }) if conditions.len() > 1)
    }

    fn regroup(&self, item: &Item, rows: &[usize]) -> Option<Option<usize>> {
        let mut entity = None;
        for span in &item.units {
            let unit = self.refused(span.block, span.len, rows).ok()?;
            if entity.is_some_and(|e| e != unit.entity) {
                return None;
            }
            entity = Some(unit.entity);
        }
        entity
    }

    fn schedule(
        &self,
        events: &[Event],
        rows: &[usize],
        items: &mut smallvec::SmallVec<[Item; 2]>,
    ) {
        let mut at = 0;
        while at < events.len() {
            let (block, len) = match events[at..] {
                [Event::Select(a), Event::Commit(b), ..] if a == b => (a, 2),
                [Event::Select(b), ..] | [Event::Commit(b), ..] => (b, 1),
                [] => break,
            };
            let unit = match rows.is_empty() {
                true => None,
                false => self.unit(block, len, rows),
            };
            let merged = unit.as_ref().is_some_and(|unit| {
                self.merge(
                    items,
                    Span {
                        block,
                        start: at,
                        len,
                    },
                    unit,
                )
            });
            if !merged {
                items.push(Item {
                    units: smallvec::smallvec![Span {
                        block,
                        start: at,
                        len,
                    }],
                    gate: self.plan.gate(block),
                    domain: unit.as_ref().map(|unit| unit.entity),
                    written: unit
                        .map(|unit| unit.writes.into_iter().collect())
                        .unwrap_or_default(),
                });
            }
            at += len;
        }
    }

    fn merge(&self, items: &mut [Item], entry: Span, unit: &Unit) -> bool {
        let Some(target) = items.iter().rposition(|item| {
            item.domain == Some(unit.entity) && item.gate == self.plan.gate(entry.block)
        }) else {
            return false;
        };
        let effects = |block: usize| self.plan.fusions.effects(self.plan, block);
        if target + 1 < items.len() {
            let Some(own) = effects(entry.block) else {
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
        let reads = unit
            .programs
            .iter()
            .flat_map(|p| p.program().site_keys.iter().flatten());
        let blocked = reads.clone().any(|key| {
            item.written
                .iter()
                .any(|(w, readable)| match Sheet::related(key, w) {
                    None => false,
                    Some(Ordering::Equal | Ordering::Greater) => !readable,
                    Some(Ordering::Less) => true,
                })
        });
        let nested = unit.writes.iter().any(|(key, _)| {
            item.written.iter().any(|(w, _)| {
                matches!(
                    Sheet::related(key, w),
                    Some(Ordering::Less | Ordering::Greater)
                )
            })
        });
        if blocked || nested {
            return false;
        }
        item.units.push(entry);
        item.written.extend(unit.writes.iter().cloned());
        true
    }

    fn unit(&self, block: usize, len: usize, rows: &[usize]) -> Option<Unit<'s>> {
        match self.refused(block, len, rows) {
            Ok(unit) => Some(unit),
            Err(why) => {
                if Census::on() {
                    Census::record(format!("policy unit refused | {why}"), rows.len(), 0);
                }
                None
            }
        }
    }

    fn refused(&self, block: usize, len: usize, rows: &[usize]) -> Result<Unit<'s>, &'static str> {
        let plan = self.plan;
        let (entity, programs, writes) = match (&plan.flat(block).table, &plan.rule(block).kind) {
            (Some(table), BlockKind::DecisionTable(ir)) => {
                if self.owners[block].is_some() {
                    return Err("member table");
                }
                if len != 2 {
                    return Err("table split select");
                }
                if !self.quiet(block) {
                    return Err("table cells read fields");
                }
                if !plan.fusions.table(block, ir) {
                    return Err("table not scalar");
                }
                let writes: smallvec::SmallVec<[(Arc<str>, bool); 2]> = table
                    .picked()
                    .iter()
                    .map(|o| (o.field.clone(), true))
                    .collect();
                let mut programs = smallvec::SmallVec::<[&LaneProgram; 4]>::new();
                table.programs_into(&mut programs);
                (None, programs, writes)
            }
            (Some(_), _) => return Err("table plan on other block"),
            (None, _) => {
                let entity = match self.owners[block] {
                    Some(_) => {
                        let at = self.entity_of(block).ok_or("member block without entity")?;
                        self.supported(at, block, rows)
                            .then_some(Some(at))
                            .ok_or("member block unsupported")?
                    }
                    None => None,
                };
                let native = match entity {
                    Some(_) => Pass::native(plan, block).ok_or("member block not native")?,
                    None if plan.flat(block).iterated => return Err("iterated block"),
                    None => plan.flat(block).native().ok_or("block not native")?,
                };
                match (native, len) {
                    (Native::Expression { key, program }, 1) => (
                        entity,
                        smallvec::smallvec![program.as_ref()],
                        smallvec::smallvec![(key.clone(), true)],
                    ),
                    (Native::Match { ir, .. }, 2) if self.quiet(block) => (
                        entity,
                        Pass::programs(native).into(),
                        smallvec::smallvec![(ir.key.clone(), true)],
                    ),
                    (Native::Match { .. }, 2) => return Err("match arm values read fields"),
                    (Native::Assertion { ir, conditions }, 1) => (
                        entity,
                        conditions.iter().collect(),
                        smallvec::smallvec![(ir.output.clone(), false)],
                    ),
                    _ => return Err("split select and commit"),
                }
            }
        };
        let plain = programs.iter().all(|program| {
            let p = program.program();
            !(p.writes_env || p.chain || p.opaque() || p.rows)
        });
        if !plain {
            return Err("program needs row scope");
        }
        let clear = entity.is_some()
            || writes.iter().all(|(key, _)| {
                !self
                    .sheet
                    .entities
                    .iter()
                    .any(|e| e.active && Sheet::related(key, &e.path).is_some())
            });
        match clear {
            true => Ok(Unit {
                entity,
                programs,
                writes,
            }),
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
                self.sink(&fused.sinks, leaves, None, rows);
                self.diagnosed(pending);
                self.fail(rows, &failed);
            }
            Some(at) => {
                let (kids, parents) = self.kids(at, rows);
                let (leaves, failed) = self.member_outs(at, &fused.program, &kids, &parents);
                let pending = self.member_staged(blocks, &parents);
                self.sink(&fused.sinks, leaves, Some((at, &kids)), rows);
                self.member_diagnosed(at, pending, &kids, &parents);
                self.member_fail(&parents, &failed);
            }
        }
    }

    pub(super) fn sink(
        &mut self,
        sinks: &[Sink],
        leaves: impl IntoIterator<Item = Leaf<'a>>,
        member: Option<(usize, &Rc<[usize]>)>,
        rows: &[usize],
    ) {
        let count = member.map_or(rows.len(), |(_, kids)| kids.len());
        let mut leaves = leaves.into_iter();
        for sink in sinks {
            let leaf = match sink {
                Sink::Write(_) => leaves.next().unwrap_or_else(|| Leaf::nulls(count)),
                Sink::Assert(ir) if member.is_none() && Self::conjunction(ir) => {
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
