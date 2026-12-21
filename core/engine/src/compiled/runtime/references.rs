//! A relationship is a selection of pool ordinals fixed at admission.
//! The selected IDs may themselves be overwritten. Only stores proven
//! to preserve ordinals can keep the references as field projections.
//! All other relationships share live receiver handles from the start.
use super::{
    domain, expression::RecordUse, identity, proof, Data, Domain, Id, Key, Map, Object, Op, Program,
};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Leaf, ListMask, Records};
use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Values;
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(crate) struct Plan(Option<Independent>);

struct Independent {
    // A read-only native pool is already field-backed. Promotion of
    // dynamic receivers is reserved for a proven independent writer.
    member: Option<proof::Member>,
    // The first consuming physical interval after each changed version.
    // There is no refresh between adjacent stores to the same pool.
    reads: Vec<usize>,
}

impl Plan {
    pub(crate) fn link(program: &Program, pool: &str, links: &[(Key, bool)]) -> Self {
        let independent = Independent::link(program, pool, links);
        Census::domain(
            if independent.is_some() {
                "reference field plan"
            } else {
                "reference receiver plan"
            },
            links.len(),
            0,
        );
        Self(independent)
    }
}

// Named members can see a parent under an injected field. Domain::wrap
// preserves an explicit field (including null), so keep the lexical read
// as well as the possible parent read. A whole item includes that field.
fn read_paths<'a>(map: Option<&'a Map>, key: &'a str) -> impl Iterator<Item = Cow<'a, str>> {
    let injected = map.and_then(|map| {
        if map.name.as_deref() == Some(key) {
            let (_, parent) = map.owner.as_ref()?;
            Some(Cow::Borrowed(parent.as_ref()))
        } else {
            map.owner_path(key)
        }
    });
    std::iter::once(Cow::Borrowed(key)).chain(injected)
}

impl Independent {
    fn link(program: &Program, pool: &str, links: &[(Key, bool)]) -> Option<Self> {
        let related = |path: &str| {
            path.is_empty() || links.iter().any(|(key, _)| DotPath::overlaps(key, path))
        };
        let visible = |path: &str| related(path) || DotPath::overlaps(pool, path);
        let exposes_shell = |path: &str| {
            path.is_empty()
                || DotPath::overlaps(pool, path)
                || links.iter().any(|(key, _)| DotPath::within(key, path))
        };
        let mut member = None;
        let mut reads = Vec::new();
        let mut dirty = true;
        let mut nested_read = false;
        // Inspect the actual linked bodies once. A conditional consumer
        // sees the version at its demand. A conditional pool writer, or a
        // writer that can observe the picks as it commits, needs handles.
        for (id, function) in program.functions.iter().enumerate().rev() {
            if function.receivers.iter().any(|key| exposes_shell(key)) {
                return None;
            }
            let mut end = 0;
            let mut start = 0;
            let mut stored = false;
            for (pc, op) in function.code.iter().enumerate() {
                if pc >= end {
                    start = pc;
                    stored = false;
                    end = pc + op.block.as_ref().map_or(1, |b| b.issues.len());
                }
                let mut read = false;
                let mut store = false;
                for step in op.sources() {
                    if step.expose.iter().any(|key| exposes_shell(key))
                        || step.retain.iter().any(|r| exposes_shell(&r.0))
                        || step.access.writes.iter().any(|w| related(&w.path))
                    {
                        return None;
                    }
                    if step
                        .access
                        .writes
                        .iter()
                        .any(|w| DotPath::overlaps(pool, &w.path))
                    {
                        let proof = step.proof.member.as_ref()?;
                        if id != Id::ROOT.0 || proof.path().as_ref() != pool || proof.peers() {
                            return None;
                        }
                        store = true;
                        member = Some(proof.clone());
                    }
                    let map = step.action.map.as_ref();
                    if map.is_some_and(|map| related(&map.path)) {
                        return None;
                    }
                    let mut safe = true;
                    step.action.op.expressions(|p, escapes| {
                        safe &= !p.shared() && (p.projectable() || !p.opaque_inputs());
                        for (i, path) in p
                            .reads()
                            .enumerate()
                            .flat_map(|(i, key)| read_paths(map, key).map(move |path| (i, path)))
                        {
                            let path = path.as_ref();
                            if !visible(path) {
                                continue;
                            }
                            if related(path) {
                                read = true;
                            }
                            // An escaping array element would need the
                            // original shell. A projected field can still
                            // carry a nested handle, preserved by gathering.
                            if escapes && !p.scalar() {
                                let projected = |key: &str, array: bool| {
                                    if array {
                                        path == key && p.consumes_items(i)
                                    } else {
                                        DotPath::under(path, key)
                                            || path == key && p.record_use(i) == RecordUse::View
                                    }
                                };
                                safe &= projected(pool, !store)
                                    || links.iter().any(|(key, array)| projected(key, *array));
                            }
                        }
                    });
                    if !safe {
                        return None;
                    }
                    read |= step
                        .observation
                        .operands()
                        .into_iter()
                        .flatten()
                        .any(|k| read_paths(map, k).any(|path| related(&path)));
                    read |= nested_read
                        && (matches!(step.action.op, Op::Demand(_))
                            || !step.action.needs.is_empty());
                }
                if read && (store || stored) {
                    // A register interval may issue in one pass or fall
                    // back to its stages. No path can refresh mid-interval.
                    return None;
                }
                if id != Id::ROOT.0 {
                    nested_read |= read;
                } else if store {
                    stored = true;
                    dirty = true;
                } else if read && dirty {
                    reads.push(start);
                    dirty = false;
                }
            }
        }
        Some(Self { member, reads })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Ordinal(pub usize);

// A null element has a list position but no receiver. Empty and absent
// lists have the same offsets and retain their original presence below.
pub(crate) struct Picks {
    path: Key,
    array: bool,
    ends: Vec<usize>,
    items: Vec<Option<Ordinal>>,
    matched_rows: usize,
    pending: bool,
}

impl Picks {
    pub(crate) fn new(path: Key, array: bool, rows: usize) -> Self {
        let mut ends = Vec::with_capacity(rows + 1);
        ends.push(0);
        Self {
            path,
            array,
            ends,
            items: Vec::with_capacity(rows),
            matched_rows: 0,
            pending: false,
        }
    }

    pub(crate) fn push(&mut self, slot: Option<Ordinal>) {
        self.pending |= slot.is_some();
        self.items.push(slot);
    }

    pub(crate) fn commit(&mut self, keep: bool) {
        if keep {
            self.matched_rows += usize::from(self.pending);
        } else {
            self.items.truncate(*self.ends.last().unwrap());
        }
        self.pending = false;
        self.ends.push(self.items.len());
    }

    pub(crate) fn matched(&self, row: usize) -> bool {
        self.row(row).iter().any(Option::is_some)
    }

    fn row(&self, row: usize) -> &[Option<Ordinal>] {
        &self.items[self.ends[row]..self.ends[row + 1]]
    }
}

pub(crate) struct Binding {
    pool: Key,
    paths: Vec<Picks>,
    // Compacted VM row -> validated request row.
    live: Rc<[usize]>,
    // Only these parents retain independent shells through publication.
    active: Vec<bool>,
}

// Dynamic ID fields already have a cell at every present position. For
// an aligned, fully present input, fill gaps directly from that buffer.
// The resulting column can be consumed by Lane and transferred in place
// without a sparse route back into the original IDs. Untouched arrays
// (notably empty and all-null lists) keep their actual receiver.
enum Hydration<'a> {
    Dense(&'a [Variable], Vec<Variable>),
    Sparse(Vec<(usize, Variable)>),
}

impl<'a> Hydration<'a> {
    fn bind(field: &Leaf<'a>, rows: usize, matches: usize) -> Self {
        // The existing overlay retains one pair of coordinates per
        // parent and one value per changed row. Keep it when smaller.
        let gaps = rows - matches;
        if matches == 0
            || gaps.saturating_mul(size_of::<Variable>())
                > rows.saturating_mul(size_of::<(usize, usize)>())
        {
            return Self::Sparse(Vec::new());
        }
        if let Leaf::Input(input) = field {
            let column = input.column;
            if let Values::Any(values) = column.values {
                if input.rows == rows
                    && values.len() == rows
                    && column.validity.is_none_or(|(bits, at)| {
                        at.checked_add(rows).is_some() && Bits::full(bits, at, rows)
                    })
                {
                    return Self::Dense(values, Vec::new());
                }
            }
        }
        Self::Sparse(Vec::new())
    }

    fn push(&mut self, row: usize, field: Variable) {
        match self {
            Self::Dense(prior, cells) => {
                if cells.is_empty() {
                    cells.reserve_exact(prior.len());
                }
                cells.extend_from_slice(&prior[cells.len()..row]);
                cells.push(field);
            }
            Self::Sparse(cells) => cells.push((row, field)),
        }
    }

    fn install(self, field: &mut Leaf<'a>, rows: usize) {
        match self {
            Self::Dense(prior, mut cells) if !cells.is_empty() => {
                cells.extend_from_slice(&prior[cells.len()..]);
                Census::domain("reference dense cells", cells.len(), size_of::<Variable>());
                *field = Leaf::Any(cells.into());
            }
            Self::Sparse(cells) if !cells.is_empty() => {
                *field = field.replace_present(rows, cells);
            }
            _ => {}
        }
    }
}

impl Binding {
    pub(crate) fn prepare(
        plan: Option<&Plan>,
        pool: &Key,
        paths: Vec<Picks>,
        live: &Rc<[usize]>,
        sure: Option<&[bool]>,
        data: &mut Data<'_>,
    ) -> Option<Self> {
        let slot = data.fields.first_slot(pool)?;
        let admitted = |row: usize| sure.is_none_or(|keep| keep[live[row]]);
        let mut active = Vec::new();
        let mut count = 0;
        if let Some(plan) = plan.and_then(|p| p.0.as_ref()) {
            if let Some(input) = plan.member.as_ref().and_then(|m| m.bind(data)) {
                if let Some(records) = Domain::promote(&input, |row, ids| {
                    !admitted(row) || identity::observes(data, row, Some(pool), ids)
                }) {
                    *data.fields.leaf_mut(slot) = records;
                }
            }
            let leaf = &data.fields[slot].1;
            // A stored pool already has the handles we need. Only a
            // structural pool or a mixture can have independent rows.
            if !leaf.stable_cells() {
                let all = Domain::fields_only(leaf);
                active.reserve_exact(data.rows);
                for row in 0..live.len() {
                    let independent = admitted(row)
                        && (all
                            || leaf
                                .origin(row)
                                .is_some_and(|(v, _)| Domain::fields_only(v)));
                    active.push(independent);
                    count += usize::from(independent);
                }
            }
        }
        let bound = Self {
            pool: pool.clone(),
            paths,
            live: live.clone(),
            active,
        };
        // Keep aliasing parents together with their real handles. The
        // ordinary member instruction already partitions these sources.
        if count != data.rows {
            // Only a complete admission has the exact counts collected
            // by Picks::commit. A split or later projection stays sparse.
            bound.handles(data, slot, count == 0 && sure.is_none(), |row| {
                admitted(row) && (count == 0 || !bound.active[row])
            });
        }
        Census::domain("reference independent parents", count, 0);
        (count != 0).then_some(bound)
    }

    // Materialize the pool once, never once per pick. All paths into an
    // item then share its handle. At public escape, ownership of nested
    // fields has already been established by the ordinary output adapter.
    fn handles(
        &self,
        data: &mut Data<'_>,
        slot: usize,
        complete: bool,
        selected: impl Fn(usize) -> bool,
    ) {
        let leaf = &data.fields[slot].1;
        let stable = leaf.stable_cells();
        let stored = match leaf {
            Leaf::Any(_) | Leaf::Input(_) | Leaf::Typed(_) if stable => leaf.native_storage(),
            _ => None,
        };
        let mut pools = Vec::new();
        let mut cells: Vec<_> = self
            .paths
            .iter()
            .map(|path| {
                let slot = data.fields.first_slot(&path.path)?;
                let matched = if complete { path.matched_rows } else { 0 };
                Some((
                    slot,
                    Hydration::bind(&data.fields[slot].1, data.rows, matched),
                ))
            })
            .collect();
        let mut parents = 0;
        let mut shared = 0;
        for (row, &original) in self.live.iter().enumerate() {
            if !selected(row) {
                continue;
            }
            let mut matches = self
                .paths
                .iter()
                .zip(&mut cells)
                .filter(|(path, _)| path.matched(original))
                .peekable();
            if matches.peek().is_none() {
                continue;
            }
            let value = match stored {
                Some(column) => {
                    let Some(value) = column.borrowed(row) else {
                        continue;
                    };
                    Cow::Borrowed(value)
                }
                None => Cow::Owned(leaf.materialize(row)),
            };
            let Variable::Array(items) = value.as_ref() else {
                continue;
            };
            parents += 1;
            let items = items.borrow();
            let mut resolve = |pick: &Option<Ordinal>| {
                shared += usize::from(pick.is_some());
                pick.and_then(|slot| items.get(slot.0))
                    .cloned()
                    .unwrap_or(Variable::Null)
            };
            for (path, target) in matches {
                let picks = path.row(original);
                let field = if path.array {
                    Variable::from_array(picks.iter().map(&mut resolve).collect())
                } else {
                    resolve(&picks[0])
                };
                let (_, values) = target.as_mut().expect("bound reference field");
                values.push(row, field);
            }
            drop(items);
            if !stable {
                pools.push((row, value.into_owned()));
            }
        }
        if parents == 0 {
            return;
        }
        Census::domain("reference pool handles", parents, 0);
        Census::domain("reference positions shared", shared, 0);
        if stored.is_some() {
            Census::domain("reference pool handles borrowed", parents, 0);
        }
        if !pools.is_empty() {
            let field = data.fields.leaf_mut(slot);
            *field = field.replace_present(data.rows, pools);
        }
        for (slot, values) in cells.into_iter().flatten() {
            values.install(data.fields.leaf_mut(slot), data.rows);
        }
    }

    pub(crate) fn publish(&self, data: &mut Data<'_>) {
        if let Some(slot) = data.fields.first_slot(&self.pool) {
            self.handles(data, slot, false, |row| self.active[row]);
        }
    }

    pub(super) fn project(&self, data: &mut Data<'_>) {
        let slot = data
            .fields
            .first_slot(&self.pool)
            .expect("bound reference pool");
        let source = data.fields[slot].1.clone();
        let groups = if Domain::fields_only(&source) && self.active.iter().all(|v| *v) {
            Vec::new()
        } else {
            Domain::field_groups(&source)
        };
        let mut fallback: Vec<usize> = Vec::new();
        for group in groups
            .iter()
            .map(Some)
            .chain(groups.is_empty().then_some(None))
        {
            // A sparse return can add another physical source. Open
            // each compatible selection against its own pool offsets.
            let count = group.map_or(data.rows, |g| g.len());
            let parent = |i| group.map_or(i, |g| g[i]);
            let selected = (0..count).filter(|&i| self.active[parent(i)]);
            let rows = if selected.clone().count() == count {
                group.cloned()
            } else {
                Some(selected.map(parent).collect::<Rc<[usize]>>())
            };
            let n = rows.as_ref().map_or(count, |r| r.len());
            if n == 0 {
                continue;
            }
            let local = |i| rows.as_ref().map_or(i, |r| r[i]);
            let picked = rows.as_ref().map(|rows| source.borrow_rows(rows));
            let (domain, invalid) = Domain::open_fields(
                picked.as_ref().unwrap_or(&source),
                true,
                domain::Inspection::default(),
                false,
                None,
            );
            if !invalid.is_empty() || domain.items.root().is_some() {
                fallback.extend((0..n).map(local));
                continue;
            }
            Census::domain("reference projection parents", n, 0);
            for path in &self.paths {
                let Some(slot) = data.fields.first_slot(&path.path) else {
                    continue;
                };
                let prior = &data.fields[slot].1;
                let part = rows.as_ref().map(|rows| prior.borrow_rows(rows));
                let Some(view) = path.project(&domain, part.as_ref().unwrap_or(prior), n, |i| {
                    self.live[local(i)]
                }) else {
                    fallback.extend((0..n).map(local));
                    break;
                };
                let value = match &rows {
                    None => view,
                    Some(rows) => {
                        let mut at: Vec<_> = (0..data.rows).map(|row| (0, row)).collect();
                        for (i, &row) in rows.iter().enumerate() {
                            at[row] = (1, i);
                        }
                        Leaf::overlay(vec![prior.clone(), view], at.into())
                    }
                };
                *data.fields.leaf_mut(slot) = value;
            }
        }
        if !fallback.is_empty() {
            let mut rejected = vec![0; data.rows.div_ceil(64)];
            for row in fallback {
                Bits::on(&mut rejected, row);
            }
            self.handles(data, slot, false, |row| Bits::get(&rejected, row));
        }
    }
}

impl Picks {
    fn project<'a>(
        &self,
        domain: &Domain<'a>,
        prior: &Leaf<'a>,
        rows: usize,
        original: impl Fn(usize) -> usize,
    ) -> Option<Leaf<'a>> {
        let mut index = Vec::new();
        let mut offsets = Vec::with_capacity(rows + 1);
        offsets.push(0i32);
        let mut valid = Bits::ones(rows);
        let mut nulls = Vec::new();
        let mut unchanged = Vec::new();
        let preserve_lists = self.array && prior.stable_cells();
        for row in 0..rows {
            let range = domain.range(row);
            let picks = self.row(original(row));
            // Hydration leaves an empty or all-null list untouched. In
            // dynamic storage another caller field may share that list.
            if preserve_lists && !picks.iter().any(Option::is_some) {
                unchanged.push(row);
            }
            if picks.is_empty() && (!self.array || prior.null(row)) {
                Bits::set(&mut valid, row, false);
                if !self.array {
                    index.push(0);
                }
            }
            for &pick in picks {
                match pick {
                    Some(Ordinal(i)) if i < range.len() => index.push(range.start + i),
                    Some(_) => return None,
                    None => {
                        nulls.push(index.len());
                        index.push(0);
                    }
                }
            }
            offsets.push(i32::try_from(index.len()).ok()?);
        }
        if domain.items.rows == 0 || unchanged.len() == rows {
            // Only empty, missing, or null positions are reachable.
            return Some(prior.clone());
        }
        Census::domain("reference positions projected", index.len(), 0);
        let mut items = domain.items.borrow_rows(&Rc::from(index));
        if !nulls.is_empty() {
            let mut alive = Bits::ones(items.rows);
            let mut mask = vec![0; items.rows.div_ceil(64)];
            for i in nulls {
                Bits::on(&mut mask, i);
                Bits::set(&mut alive, i, false);
            }
            items.restrict_mask(&alive.into());
            items.nulls = Some(mask.into());
        }
        if self.array {
            let (fields, order) = items.record_fields();
            let records = Records::new(
                rows,
                offsets,
                ListMask::bind(valid, prior),
                fields,
                items.nulls,
            )
            .with_order(order);
            let view = Leaf::Records(Rc::new(records));
            if unchanged.is_empty() {
                return Some(view);
            }
            let mut at: Vec<_> = (0..rows).map(|row| (1, row)).collect();
            for row in unchanged {
                at[row] = (0, row);
            }
            Some(Leaf::overlay(vec![prior.clone(), view], at.into()))
        } else {
            let mut view = Object::record(items);
            if !Bits::full(&valid, 0, rows) {
                view = Leaf::nullable_record(view, valid.into());
            }
            Some(match prior.presence(rows) {
                Some(mask) => Leaf::masked(view, &mask.into()),
                None => view,
            })
        }
    }
}

#[derive(Default)]
pub(crate) struct Schedule(Arc<[(usize, usize)]>);

impl Schedule {
    pub(crate) fn link<'a>(plans: impl Iterator<Item = &'a Plan>) -> Self {
        let mut ordered = Vec::new();
        for (pool, plan) in plans.enumerate() {
            if let Some(plan) = &plan.0 {
                ordered.extend(plan.reads.iter().map(|&pc| (pc, pool)));
            }
        }
        ordered.sort_unstable();
        Self(ordered.into())
    }

    pub(crate) fn bind(&self, pools: Vec<Option<Binding>>) -> Bindings {
        Bindings {
            pools,
            reads: self.0.clone(),
        }
    }
}

pub(crate) struct Bindings {
    pools: Vec<Option<Binding>>,
    reads: Arc<[(usize, usize)]>,
}

impl Bindings {
    pub(crate) fn publish(&self, data: &mut Data<'_>) {
        for pool in self.pools.iter().flatten() {
            pool.publish(data);
        }
    }
}

// The VM executes its usual loop to the next bound interval. No
// per-instruction reference lookup is required, even with many pools.
pub(super) struct Intervals<'s> {
    pending: &'s [(usize, usize)],
    pools: &'s [Option<Binding>],
    end: usize,
    stop: usize,
}

impl<'s> Intervals<'s> {
    pub fn new(bindings: Option<&'s Bindings>, end: usize) -> Self {
        let (pending, pools) = match bindings {
            Some(bound) => (bound.reads.as_ref(), bound.pools.as_slice()),
            None => (&[][..], &[][..]),
        };
        Self {
            pending,
            pools,
            end,
            stop: pending.first().map_or(end, |p| p.0),
        }
    }

    #[inline]
    pub fn advance(&mut self, next: usize, apply: impl FnMut(&Binding)) -> bool {
        if next < self.stop {
            return true;
        }
        if next >= self.end {
            return false;
        }
        self.refresh(next, apply);
        true
    }

    fn refresh(&mut self, next: usize, mut apply: impl FnMut(&Binding)) {
        while let Some((&(pc, pool), rest)) = self.pending.split_first() {
            if pc > next {
                break;
            }
            if let Some(binding) = &self.pools[pool] {
                apply(binding);
            }
            self.pending = rest;
        }
        self.stop = self.pending.first().map_or(self.end, |p| p.0);
    }
}
