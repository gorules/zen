//! A logical row is a view of immutable source columns. Until the first
//! divergence all rows have the same sequence, so no row directory is
//! needed. A later selection only indexes the events actually reached.
//! Samples, command timings and frozen values stay at their issuing wave.
use super::observation::{movement, Results, Sample, View};
use super::*;
use crate::compiled::core::list::Offsets;
use crate::compiled::leaf::{Bits, Leaf};
use std::ops::Range;

#[derive(Clone, Debug, Default)]
pub(crate) struct Children<'a> {
    source: Option<Rc<Events<'a>>>,
    row: usize,
}

impl<'a> Children<'a> {
    pub(super) fn new(source: &Rc<Events<'a>>, row: usize) -> Self {
        Self {
            source: Some(source.clone()),
            row,
        }
    }

    fn events(&self) -> Option<EventRow<'_, 'a>> {
        self.source.as_ref()?.nonempty(self.row)
    }
}

// Preserve all of the uncommon detail (including enhanced policy
// operands) when present. A graph result or a simple invocation needs
// only its immutable origin and the row coordinate.
pub(super) type Wave<'a> = (Payload<'a>, Option<Rc<Offsets>>);

#[derive(Default)]
pub(super) enum Payload<'a> {
    #[default]
    None,
    Blank,
    Results(Rc<[Leaf<'a>]>),
    // A bit marks a parent with at least one non-object item.
    // An object-only wave keeps an empty mask.
    Patch(Rc<[Leaf<'a>]>, Box<[u64]>),
    Table {
        hits: kernel::FirstHits,
        // Only the test snapshot decoder asks a graph for cell ids.
        #[cfg(test)]
        table: Arc<Lookup>,
    },
    Call(Rc<Events<'a>>),
    Reused(Rc<Events<'a>>),
    Full(Vec<Facts<'a>>),
}

impl<'a> Payload<'a> {
    pub fn classify(self, offsets: &Offsets, record: Option<impl Fn(usize) -> bool>) -> Self {
        let Self::Results(columns) = self else {
            return self;
        };
        movement("trace compact patch items", offsets.len(), 0);
        let mut mask = Box::<[u64]>::default();
        if let Some(record) = record {
            for row in 0..offsets.rows() {
                if offsets.range(row).all(&record) {
                    continue;
                }
                if mask.is_empty() {
                    let words = offsets.rows().div_ceil(64);
                    movement("trace patch mask words", words, size_of::<u64>());
                    mask = vec![0; words].into_boxed_slice();
                }
                Bits::on(&mut mask, row);
            }
        }
        Self::Patch(columns, mask)
    }

    pub fn full(facts: Vec<Facts<'a>>) -> Self {
        if facts.is_empty() {
            Self::None
        } else {
            Self::Full(facts)
        }
    }
}

struct Column<'a> {
    site: Site,
    input: View<'a>,
    output: View<'a>,
    ns: u64,
    payload: Payload<'a>,
    offsets: Option<Rc<Offsets>>,
}

#[derive(Clone, Copy)]
struct Cursor {
    ordinal: usize,
    column: usize,
    sample: usize,
    fact: usize,
    failed: bool,
}

// Only allocate after an actual divergence. Dense sources after a
// branch are shared by all rows again. Their order relative to the
// sparse sources is given by the sparse cursor's logical ordinal.
#[derive(Default)]
struct Sparse {
    rows: Vec<Vec<Cursor>>,
    dense: Vec<usize>,
}

#[derive(Default)]
pub(crate) struct Events<'a> {
    rows: usize,
    hint: usize,
    columns: Vec<Column<'a>>,
    prefix: usize,
    index: Option<Box<Sparse>>,
    #[cfg(test)]
    decoded: std::cell::OnceCell<Vec<Vec<Snapshot<'a>>>>,
}

impl std::fmt::Debug for Events<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Events")
            .field("rows", &self.rows)
            .field("columns", &self.columns.len())
            .field("prefix", &self.prefix)
            .finish()
    }
}

pub(super) fn facts<'a>(size: usize) -> Vec<Facts<'a>> {
    let values = Vec::with_capacity(size);
    if size != 0 {
        movement("trace fact allocations", 1, 0);
        movement("trace fact reserved", values.capacity(), size_of::<Facts>());
    }
    values
}

// Every producer knows its count or a tight upper bound. Charge a
// fallback explicitly if a future producer appends beyond that bound.
pub(super) fn push_fact<'a>(facts: &mut Vec<Facts<'a>>, fact: Facts<'a>) {
    let before = facts.capacity();
    facts.push(fact);
    if facts.capacity() != before {
        let label = if before == 0 {
            "trace fact allocations"
        } else {
            "trace fact growth"
        };
        movement(label, 1, 0);
        movement(
            "trace fact reserved",
            facts.capacity() - before,
            size_of::<Facts>(),
        );
    }
}

pub(super) fn blanks<'a>(size: usize) -> Vec<Facts<'a>> {
    let mut values = facts(size);
    values.resize_with(size, Facts::default);
    values
}

// A linked size is a hint for the first actual event only. Do not
// reserve a whole graph on entry, or size nested logs by caller width.
impl<'a> Events<'a> {
    pub(super) fn new(rows: usize, hint: usize) -> Self {
        Self {
            rows,
            hint,
            ..Self::default()
        }
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }

    pub fn row(&self, row: usize) -> EventRow<'_, 'a> {
        assert!(row < self.rows);
        EventRow { source: self, row }
    }

    fn nonempty(&self, row: usize) -> Option<EventRow<'_, 'a>> {
        let events = self.row(row);
        (events.len() != 0).then_some(events)
    }

    pub(super) fn freeze(self) -> Rc<Self> {
        movement(
            "trace event owners",
            1,
            size_of::<Self>() + 2 * size_of::<usize>(),
        );
        Rc::new(self)
    }

    fn reserve(&mut self, additional: usize) {
        let capacity = self.columns.capacity();
        if capacity - self.columns.len() >= additional {
            return;
        }
        if capacity == 0 {
            self.columns.reserve_exact(additional.max(self.hint));
            movement("trace event allocations", 1, 0);
        } else {
            self.columns.reserve(additional);
            movement("trace event growth", 1, 0);
        }
        movement(
            "trace event reserved",
            self.columns.capacity() - capacity,
            size_of::<Column>(),
        );
    }

    fn diverge(&mut self) -> &mut Sparse {
        self.index.get_or_insert_with(|| {
            let mut index = Box::<Sparse>::default();
            index.rows.reserve_exact(self.rows);
            index.rows.resize_with(self.rows, Vec::new);
            movement("trace index owners", 1, size_of::<Sparse>());
            movement(
                "event storage allocated",
                index.rows.capacity(),
                size_of::<Vec<Cursor>>(),
            );
            index
        })
    }

    fn share(&mut self, column: usize) {
        if let Some(index) = &mut self.index {
            let before = index.dense.capacity();
            index.dense.push(column);
            if index.dense.capacity() != before {
                movement(
                    "trace dense index reserved",
                    index.dense.capacity() - before,
                    size_of::<usize>(),
                );
            }
            movement("trace dense index slots", 1, size_of::<usize>());
        } else {
            self.prefix += 1;
        }
    }

    fn route(&mut self, row: usize, mut cursor: Cursor) {
        let prefix = self.prefix;
        let index = self.diverge();
        let route = &mut index.rows[row];
        cursor.ordinal = prefix + index.dense.len() + route.len();
        Self::append(route, cursor);
    }

    fn append(route: &mut Vec<Cursor>, cursor: Cursor) {
        let before = route.capacity();
        route.push(cursor);
        if route.capacity() != before {
            let name = if before == 0 {
                "trace index allocations"
            } else {
                "trace index growth"
            };
            movement(name, 1, 0);
            movement(
                "trace index reserved",
                route.capacity() - before,
                size_of::<Cursor>(),
            );
        }
    }

    // The mapping returns (destination request, sample in this view,
    // fact row, failed). It need not be visited for an intact wave.
    pub(super) fn push(
        &mut self,
        site: Site,
        input: &View<'a>,
        output: &View<'a>,
        ns: u64,
        payload: Payload<'a>,
        offsets: Option<Rc<Offsets>>,
        count: usize,
        dense: bool,
        mut at: impl FnMut(usize) -> Option<(usize, usize, usize, bool)>,
    ) {
        if count == 0 {
            return;
        }
        let column = self.columns.len();
        let issued = if dense {
            debug_assert_eq!(count, self.rows);
            // Compare the dense proof with the general row mapping in
            // tests, including optimized test builds. Production can
            // record the entire wave without visiting any of its rows.
            #[cfg(test)]
            {
                assert_eq!(count, self.rows);
                for i in 0..count {
                    assert_eq!(at(i), Some((i, i, i, false)), "dense trace at {site:?}");
                }
            }
            self.share(column);
            count
        } else {
            let mut reached = 0;
            for i in 0..count {
                let Some((target, sample, fact, failed)) = at(i) else {
                    continue;
                };
                self.route(
                    target,
                    Cursor {
                        ordinal: 0,
                        column,
                        sample,
                        fact,
                        failed,
                    },
                );
                reached += 1;
            }
            if reached == 0 {
                return;
            }
            reached
        };
        // One detail per reached row, or one per item in the reached
        // offsets. Both the folded and the general cases are contiguous.
        if cfg!(test) || Census::on() {
            let units = match &payload {
                Payload::None => 0,
                _ => offsets.as_ref().map_or(issued, |o| o.len()),
            };
            if dense {
                movement("trace event shared rows", issued, 0);
            } else {
                movement("trace event indexed rows", issued, size_of::<Cursor>());
            }
            movement("trace event", issued, 0);
            movement("trace facts", units, 0);
            movement("trace event slots", 1, size_of::<Column>());
            if let Payload::Full(values) = &payload {
                debug_assert_eq!(values.len(), units);
                movement("trace fact slots", values.len(), size_of::<Facts>());
            } else {
                movement("trace fact shared rows", units, 0);
            }
        }
        self.reserve(1);
        self.columns.push(Column {
            site,
            input: input.clone(),
            output: output.clone(),
            ns,
            payload,
            offsets,
        });
    }

    // A conditional writer contributes its sources directly to the
    // caller. Its local row coordinates remain those of its own columns.
    pub(super) fn extend(
        &mut self,
        mut other: Self,
        aligned: bool,
        mut target: impl FnMut(usize) -> usize,
    ) {
        if other.columns.is_empty() {
            return;
        }
        let base = self.columns.len();
        if aligned {
            if cfg!(any(test, debug_assertions)) {
                assert_eq!(self.rows, other.rows);
                assert!((0..self.rows).all(|row| target(row) == row));
            }
            if self.columns.is_empty() {
                *self = other;
                return;
            }
            if self.index.is_none() {
                self.prefix += other.prefix;
                if let Some(mut index) = other.index.take() {
                    let mut moved = 0;
                    for route in &mut index.rows {
                        moved += route.len();
                        for cursor in route {
                            cursor.column += base;
                            cursor.ordinal += base;
                        }
                    }
                    movement("trace writer indices", moved, size_of::<Cursor>());
                    movement(
                        "trace writer dense indices",
                        index.dense.len(),
                        size_of::<usize>(),
                    );
                    for column in &mut index.dense {
                        *column += base;
                    }
                    self.index = Some(index);
                }
            } else {
                if let Some(extra) = &other.index {
                    let index = self.index.as_mut().unwrap();
                    let dense = self.prefix + index.dense.len();
                    let mut moved = 0;
                    for (route, source) in index.rows.iter_mut().zip(&extra.rows) {
                        let start = dense + route.len();
                        for mut cursor in source.iter().copied() {
                            cursor.column += base;
                            cursor.ordinal += start;
                            Self::append(route, cursor);
                            moved += 1;
                        }
                    }
                    movement("trace writer indices", moved, size_of::<Cursor>());
                }
                for i in 0..other.prefix {
                    self.share(base + i);
                }
                if let Some(extra) = &other.index {
                    for &column in &extra.dense {
                        self.share(base + column);
                    }
                }
            }
        } else {
            let mut moved = 0;
            for row in 0..other.rows {
                let owner = target(row);
                for mut cursor in other.row(row).cursors() {
                    cursor.column += base;
                    self.route(owner, cursor);
                    moved += 1;
                }
            }
            movement("trace writer indices", moved, size_of::<Cursor>());
        }
        self.reserve(other.columns.len());
        self.columns.append(&mut other.columns);
    }
}

#[derive(Clone, Copy)]
pub(crate) struct EventRow<'s, 'a> {
    source: &'s Events<'a>,
    row: usize,
}

// Keep a borrow of the immutable owner in the projection key. A
// sibling can reuse one row while two items of the same list cannot.
impl PartialEq for EventRow<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.source, other.source) && self.row == other.row
    }
}

impl Eq for EventRow<'_, '_> {}

impl std::hash::Hash for EventRow<'_, '_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(self.source, state);
        std::hash::Hash::hash(&self.row, state);
    }
}

// Stateful merge. Keep next() on the iterator itself so nth, skip and
// last must advance through every earlier sparse cursor exactly once.
struct Cursors<'s, 'a> {
    events: EventRow<'s, 'a>,
    range: Range<usize>,
    sparse: usize,
}

impl Iterator for Cursors<'_, '_> {
    type Item = Cursor;

    fn next(&mut self) -> Option<Cursor> {
        let i = self.range.next()?;
        let prefix = self.events.source.prefix;
        if i < prefix {
            return Some(self.events.dense(i, i));
        }
        let index = self.events.source.index.as_ref().unwrap();
        let route = &index.rows[self.events.row];
        if let Some(cursor) = route.get(self.sparse).filter(|c| c.ordinal == i) {
            self.sparse += 1;
            return Some(*cursor);
        }
        Some(self.events.dense(i, index.dense[i - prefix - self.sparse]))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}

impl ExactSizeIterator for Cursors<'_, '_> {}

impl<'s, 'a> EventRow<'s, 'a> {
    // A dense prefix has exactly one event per linked position, with
    // identical sample and fact coordinates. Leave sparse or skipped
    // invocations on the ordinary ordered decoder.
    pub(crate) fn has_mapped_items(self, position: usize, site: Site) -> bool {
        if position >= self.source.prefix {
            return false;
        }
        movement("trace mapped admission probes", 1, 0);
        let column = &self.source.columns[position];
        column.site == site
            && !matches!(column.payload, Payload::None)
            && column
                .offsets
                .as_ref()
                .is_some_and(|o| !o.range(self.row).is_empty())
    }

    pub fn len(self) -> usize {
        self.source.prefix
            + self
                .source
                .index
                .as_ref()
                .map_or(0, |index| index.dense.len() + index.rows[self.row].len())
    }

    fn dense(self, ordinal: usize, column: usize) -> Cursor {
        Cursor {
            ordinal,
            column,
            sample: self.row,
            fact: self.row,
            failed: false,
        }
    }

    fn cursor(self, i: usize) -> Cursor {
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Domain("trace cursor lookups", 1));
        let prefix = self.source.prefix;
        if i < prefix {
            return self.dense(i, i);
        }
        let index = self.source.index.as_ref().unwrap();
        let route = &index.rows[self.row];
        if index.dense.is_empty() {
            return route[i - prefix];
        }
        let before = match route.last() {
            Some(last) if last.ordinal == i => return *last,
            Some(last) if last.ordinal > i => route.partition_point(|c| c.ordinal < i),
            _ => route.len(),
        };
        if let Some(cursor) = route.get(before).filter(|c| c.ordinal == i) {
            return *cursor;
        }
        self.dense(i, index.dense[i - prefix - before])
    }

    fn cursors(self) -> Cursors<'s, 'a> {
        Cursors {
            events: self,
            range: 0..self.len(),
            sparse: 0,
        }
    }

    #[cfg(test)]
    pub fn site(self, index: usize) -> Site {
        self.source.columns[self.cursor(index).column].site
    }

    pub fn at(self, index: usize) -> Event<'s, 'a> {
        self.event(self.cursor(index))
    }

    fn event(self, cursor: Cursor) -> Event<'s, 'a> {
        #[cfg(test)]
        inspect::column(inspect::ColumnEvent::Domain("trace event reads", 1));
        let column = &self.source.columns[cursor.column];
        let row = cursor.fact;
        let range = match (&column.payload, &column.offsets) {
            (Payload::None, _) => 0..0,
            (_, Some(offsets)) => offsets.range(row),
            _ => row..row + 1,
        };
        Event {
            site: column.site,
            input: column.input.at(cursor.sample),
            output: column.output.at(cursor.sample),
            facts: FactSlice {
                payload: &column.payload,
                range,
                failed: cursor.failed,
                parent: column.offsets.as_ref().map(|_| row),
            },
            ns: column.ns,
            failed: cursor.failed,
        }
    }

    pub fn last(self) -> Option<Event<'s, 'a>> {
        Some(self.at(self.len().checked_sub(1)?))
    }

    pub fn iter(self) -> impl ExactSizeIterator<Item = Event<'s, 'a>> + use<'s, 'a> {
        self.cursors().map(move |cursor| self.event(cursor))
    }
}

pub(crate) struct Event<'s, 'a> {
    pub site: Site,
    pub input: Sample<'a>,
    pub output: Sample<'a>,
    pub facts: FactSlice<'s, 'a>,
    pub ns: u64,
    pub failed: bool,
}

impl<'s, 'a> Event<'s, 'a> {
    pub fn hits(&self) -> &'s [usize] {
        if self.facts.is_empty() {
            return &[];
        }
        let row = self.facts.range.start;
        match self.facts.payload {
            Payload::Table { hits, .. } => hits[row].as_slice(),
            Payload::Full(values) => &values[row].hits,
            _ => &[],
        }
    }
}

pub(crate) struct FactSlice<'s, 'a> {
    payload: &'s Payload<'a>,
    range: Range<usize>,
    failed: bool,
    parent: Option<usize>,
}

#[derive(Default)]
pub(crate) struct FactView<'s, 'a> {
    pub detail: Option<&'s Facts<'a>>,
    pub hits: &'s [usize],
    pub host: Option<&'s Variable>,
    pub values: Results<'a>,
    pub children: Option<EventRow<'s, 'a>>,
    pub skipped: bool,
    pub reused: bool,
    pub ordinal: Option<usize>,
}

impl<'s, 'a> FactSlice<'s, 'a> {
    pub fn len(&self) -> usize {
        self.range.len()
    }

    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }

    // Inspect the shape in the issuing wave's coordinates, even after
    // sparse routing. No result cell or child event needs to be opened.
    pub fn all_records(&self) -> bool {
        match self.payload {
            Payload::Patch(_, bits) => !Bits::get(bits, self.parent.expect("mapped patch")),
            Payload::Full(values) => values[self.range.clone()].iter().all(|f| f.record_item),
            _ => false,
        }
    }

    // Preflight a whole invocation before opening any child. The compact
    // payloads cannot contain hosts or individual skipped items.
    pub fn has_skipped_or_host(&self) -> bool {
        match self.payload {
            Payload::Full(values) => {
                let facts = &values[self.range.clone()];
                let stop = facts.iter().position(|f| f.skipped || f.host.is_some());
                let inspected = stop.map_or(facts.len(), |i| i + 1);
                movement("trace fact flags inspected", inspected, 0);
                stop.is_some()
            }
            Payload::None | Payload::Blank => false,
            _ => self.failed && !self.is_empty(),
        }
    }

    pub fn first(&self) -> Option<FactView<'s, 'a>> {
        self.iter().next()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = FactView<'s, 'a>> + '_ {
        let facts = self.range.clone().map(|row| match self.payload {
            Payload::None => unreachable!(),
            Payload::Blank => FactView::default(),
            Payload::Table { hits, .. } => FactView {
                hits: hits[row].as_slice(),
                skipped: self.failed,
                ordinal: self.parent.map(|_| row - self.range.start),
                ..Default::default()
            },
            Payload::Results(columns) | Payload::Patch(columns, _) => FactView {
                skipped: self.failed,
                ordinal: self.parent.map(|_| row - self.range.start),
                values: Results::at(columns, row),
                ..Default::default()
            },
            Payload::Call(source) | Payload::Reused(source) => FactView {
                reused: matches!(self.payload, Payload::Reused(_)),
                skipped: self.failed,
                children: source.nonempty(row),
                ordinal: self.parent.map(|_| row - self.range.start),
                ..Default::default()
            },
            Payload::Full(values) => {
                let f = &values[row];
                FactView {
                    detail: Some(f),
                    hits: &f.hits,
                    host: f.host.as_ref(),
                    values: f.values.clone(),
                    children: f.children.events(),
                    skipped: f.skipped,
                    reused: f.reused,
                    ordinal: f.ordinal,
                }
            }
        });
        #[cfg(test)]
        let facts = facts.inspect(|_| {
            inspect::column(inspect::ColumnEvent::Domain("trace fact reads", 1));
        });
        facts
    }
}

// Existing execution assertions inspect concrete rows by index. Decode
// through the same borrowed reader, only when a test asks for a slice.
// Production projection never builds or retains this expanded form.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Snapshot<'a> {
    pub site: Site,
    pub input: Sample<'a>,
    pub output: Sample<'a>,
    pub facts: Vec<Facts<'a>>,
    pub failed: bool,
}

#[cfg(test)]
impl<'a> std::ops::Deref for Events<'a> {
    type Target = [Vec<Snapshot<'a>>];

    fn deref(&self) -> &Self::Target {
        self.decoded.get_or_init(|| {
            (0..self.rows)
                .map(|row| {
                    self.row(row)
                        .iter()
                        .map(|e| {
                            let facts = e
                                .facts
                                .iter()
                                .enumerate()
                                .map(|(index, f)| {
                                    if let Some(detail) = f.detail {
                                        return detail.clone();
                                    }
                                    let children = match e.facts.payload {
                                        Payload::Call(source) | Payload::Reused(source) => {
                                            Children::new(source, e.facts.range.start + index)
                                        }
                                        _ => Children::default(),
                                    };
                                    let mut fact = Facts {
                                        children,
                                        ordinal: f.ordinal,
                                        reused: f.reused,
                                        values: f.values,
                                        skipped: f.skipped,
                                        ..Default::default()
                                    };
                                    if let Payload::Table { table, .. } = e.facts.payload {
                                        table.restore_hit(&mut fact, f.hits.first().copied());
                                    }
                                    fact
                                })
                                .collect();
                            Snapshot {
                                site: e.site,
                                input: e.input,
                                output: e.output,
                                facts,
                                failed: e.failed,
                            }
                        })
                        .collect()
                })
                .collect()
        })
    }
}

#[cfg(test)]
impl<'a> std::ops::Deref for Children<'a> {
    type Target = [Snapshot<'a>];

    fn deref(&self) -> &Self::Target {
        match &self.source {
            Some(events) => &events[self.row],
            None => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inspect::ColumnEvent;

    fn units(log: &[ColumnEvent], operation: &str) -> usize {
        log.iter()
            .map(|event| match event {
                ColumnEvent::Trace(name, count) if *name == operation => *count,
                _ => 0,
            })
            .sum()
    }

    fn record(events: &mut Events<'_>, site: usize, selected: Option<usize>) {
        let view = View::default();
        let count = selected.map_or(events.len(), |_| 1);
        events.push(
            Site(site),
            &view,
            &view,
            site as u64,
            Payload::Blank,
            None,
            count,
            selected.is_none(),
            |i| Some((selected.unwrap_or(i), i, i, false)),
        );
    }

    #[test]
    fn full_fact_preflight_counts_only_the_inspected_range() {
        let mut entries = vec![Facts::default(); 5];
        entries[1].host = Some(Variable::Null);
        entries[3].skipped = true;
        let payload = Payload::full(entries);
        for (range, blocked, read) in [(0..5, true, 2), (2..5, true, 2), (4..5, false, 1)] {
            let facts = FactSlice {
                payload: &payload,
                range,
                failed: false,
                parent: Some(0),
            };
            inspect::record_columns();
            assert_eq!(facts.has_skipped_or_host(), blocked);
            assert_eq!(
                units(&inspect::columns(), "trace fact flags inspected"),
                read
            );
        }
    }

    #[test]
    fn sparse_cursors_and_shared_suffix_keep_logical_ordinals() {
        inspect::record_columns();
        let mut root = Events::new(17, 1);
        record(&mut root, 0, None);
        record(&mut root, 1, Some(8));
        for site in 2..514 {
            record(&mut root, site, None);
        }
        let mut writer = Events::new(17, 4);
        record(&mut writer, 514, None);
        record(&mut writer, 515, Some(8));
        record(&mut writer, 516, None);
        record(&mut writer, 517, Some(3));
        root.extend(writer, true, |row| row);
        record(&mut root, 518, Some(8));
        record(&mut root, 519, None);
        let log = inspect::columns();
        assert_eq!(units(&log, "trace event slots"), 520);
        assert_eq!(units(&log, "trace event shared rows"), 516 * 17);
        assert_eq!(units(&log, "trace event indexed rows"), 4);
        assert_eq!(units(&log, "trace writer indices"), 2);
        assert_eq!(units(&log, "trace event allocations"), 2);
        assert!(units(&log, "trace event growth") > 0);
        assert_eq!(units(&log, "trace fact allocations"), 0);
        let index = root.index.as_ref().unwrap();
        assert_eq!(index.rows.iter().map(Vec::len).sum::<usize>(), 4);
        assert_eq!(index.dense.len(), 515);

        for row in [0, 3, 8, 16] {
            let events = root.row(row);
            let expected: Vec<_> = (0..520)
                .filter(|&site| match site {
                    1 | 515 | 518 => row == 8,
                    517 => row == 3,
                    _ => true,
                })
                .map(Site)
                .collect();
            assert_eq!(events.iter().map(|e| e.site).collect::<Vec<_>>(), expected);
            for (i, site) in expected.iter().enumerate() {
                assert_eq!(events.site(i), *site);
                assert_eq!(events.at(i).ns, site.0 as u64);
            }
            for i in [0, 1, 2, 512, 514, events.len() - 1] {
                assert_eq!(events.iter().nth(i).unwrap().site, expected[i]);
                assert_eq!(
                    events.iter().skip(i).map(|e| e.site).collect::<Vec<_>>(),
                    expected[i..]
                );
            }
            assert_eq!(events.iter().last().unwrap().site, Site(519));
            assert_eq!(events.last().unwrap().site, Site(519));
        }
    }

    #[test]
    fn aligned_writer_can_transfer_a_sparse_directory_then_scatter_into_its_parent() {
        let mut writer = Events::new(2, 1);
        record(&mut writer, 0, None);
        let mut inner = Events::new(2, 3);
        record(&mut inner, 1, None);
        record(&mut inner, 2, Some(0));
        record(&mut inner, 3, None);
        writer.extend(inner, true, |row| row);
        let mut parent = Events::new(6, 2);
        record(&mut parent, 4, None);
        parent.extend(writer, false, |row| [1, 4][row]);
        record(&mut parent, 5, None);
        let sites = |row| parent.row(row).iter().map(|e| e.site.0).collect::<Vec<_>>();
        assert_eq!(sites(0), [4, 5]);
        assert_eq!(sites(1), [4, 0, 1, 2, 3, 5]);
        assert_eq!(sites(4), [4, 0, 1, 3, 5]);
    }

    #[test]
    fn allocations_and_fallback_growth_charge_actual_capacities() {
        inspect::record_columns();
        let mut facts = facts(1);
        push_fact(&mut facts, Facts::default());
        push_fact(&mut facts, Facts::default());
        let capacity = facts.capacity();
        let log = inspect::columns();
        assert_eq!(units(&log, "trace fact allocations"), 1);
        assert_eq!(units(&log, "trace fact growth"), 1);
        assert_eq!(units(&log, "trace fact reserved"), capacity);
    }
}
