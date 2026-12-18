use super::collect::{Fact, Level, Record, Slot, Template};
use super::rows::RowWriter;
use crate::compiled::graph::data::{Data, Keys, Layer};
use crate::compiled::merge::Merge;
use smallvec::SmallVec;
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::symbol::Symbol;

pub(crate) type Masked<'a> = (crate::compiled::leaf::Leaf<'a>, Option<Rc<[u64]>>);

pub(crate) enum Cols<'a> {
    Owned(Vec<crate::compiled::leaf::Leaf<'static>>),
    Rows(Rc<[Variable]>, Arc<ResultKeys>),
    Lazy(Vec<Masked<'a>>, Option<Rc<[usize]>>),
}

impl<'a> Cols<'a> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Cols::Owned(leaves) => leaves.len(),
            Cols::Rows(_, keys) => keys.paths.len(),
            Cols::Lazy(leaves, _) => leaves.len(),
        }
    }

    fn listed(
        &self,
        index: usize,
        position: usize,
    ) -> Option<(&crate::compiled::leaf::Leaf<'a>, usize)> {
        match self {
            Cols::Owned(_) | Cols::Rows(..) => None,
            Cols::Lazy(leaves, rows) => {
                let row = match rows {
                    Some(rows) => *rows.get(position)?,
                    None => position,
                };
                let (leaf, present) = leaves.get(index)?;
                if present
                    .as_ref()
                    .is_some_and(|present| !crate::compiled::leaf::Bits::get(present, row))
                {
                    return None;
                }
                Some((leaf, row))
            }
        }
    }

    fn plain(&self, index: usize) -> Option<(zen_expression::lane::Column<'_>, u8)> {
        match self {
            Cols::Owned(leaves) => leaves.get(index)?.plain(),
            Cols::Lazy(leaves, None) => match leaves.get(index)? {
                (leaf, None) => leaf.plain(),
                _ => None,
            },
            Cols::Rows(..) | Cols::Lazy(..) => None,
        }
    }

    pub(crate) fn get(&self, index: usize, position: usize) -> Variable {
        match self {
            Cols::Owned(leaves) => leaves[index].get(position),
            Cols::Rows(values, keys) => values[position]
                .dot(&keys.paths[index])
                .unwrap_or(Variable::Null),
            Cols::Lazy(leaves, rows) => {
                let row = match rows {
                    Some(rows) => rows[position],
                    None => position,
                };
                let (leaf, present) = &leaves[index];
                match present
                    .as_ref()
                    .is_some_and(|present| !crate::compiled::leaf::Bits::get(present, row))
                {
                    true => Variable::Null,
                    false => leaf.shared(row),
                }
            }
        }
    }
}

pub(crate) struct ResultKeys {
    pub(crate) keys: Arc<[Arc<str>]>,
    pub(crate) paths: Box<[Arc<str>]>,
    pub(crate) named: bool,
    sorted: Option<Box<[(u32, Box<str>)]>>,
}

impl ResultKeys {
    pub(crate) fn new(keys: Arc<[Arc<str>]>, named: bool, prefix: Option<&str>) -> Self {
        let paths = keys
            .iter()
            .map(|key| match prefix {
                Some(prefix) => Arc::from(format!("{prefix}.{key}")),
                None => key.clone(),
            })
            .collect();
        let mut order: Vec<u32> = (0..keys.len() as u32).collect();
        order.sort_by(|a, b| keys[*a as usize].cmp(&keys[*b as usize]));
        let distinct = order
            .windows(2)
            .all(|pair| keys[pair[0] as usize] != keys[pair[1] as usize]);
        let sorted = distinct.then(|| {
            order
                .into_iter()
                .enumerate()
                .map(|(i, k)| {
                    let mut text = String::new();
                    if i > 0 {
                        text.push(',');
                    }
                    super::value::write_str(&keys[k as usize], &mut text);
                    text.push(':');
                    (k, text.into_boxed_str())
                })
                .collect()
        });
        Self {
            keys,
            paths,
            named,
            sorted,
        }
    }
}

pub(crate) enum Facts<'a> {
    None,
    Results((Arc<ResultKeys>, Cols<'a>)),
    First(Vec<Option<u32>>),
    Branches(Vec<SmallVec<[u32; 4]>>),
    Rows(Vec<Fact>),
    Collected(super::record::RuleHits),
    Loop(Rc<[(u32, u32)]>, Box<Facts<'a>>),
}

impl Facts<'_> {
    fn at(&self, position: usize) -> Fact {
        match self {
            Facts::None => Fact::None,
            Facts::Results((keys, leaves)) => Fact::Results(
                keys.keys
                    .iter()
                    .enumerate()
                    .map(|(index, key)| (key.clone(), leaves.get(index, position)))
                    .collect(),
            ),
            Facts::First(rules) => match rules.get(position).copied().flatten() {
                Some(rule) => Fact::Hit(rule),
                None => Fact::None,
            },
            Facts::Branches(taken) => {
                Fact::Branches(taken.get(position).cloned().unwrap_or_default())
            }
            Facts::Rows(facts) => facts.get(position).cloned().unwrap_or(Fact::None),
            Facts::Collected(rules) => Fact::Hits(rules.get(position).cloned().unwrap_or_default()),
            Facts::Loop(spans, inner) => {
                let Some(&(start, count)) = spans.get(position) else {
                    return Fact::None;
                };
                Fact::Items(
                    (start..start + count)
                        .map(|item| inner.at(item as usize))
                        .collect(),
                )
            }
        }
    }
}

pub(crate) enum Value<'a> {
    Null,
    Data(Rc<Data<'a>>),
}

impl Value<'_> {
    fn row(&self, position: usize) -> Variable {
        match self {
            Value::Null => Variable::Null,
            Value::Data(data) => data.materialize_row(position),
        }
    }
}

pub(crate) enum Encoding<'a> {
    Request,
    Null,
    Passed,
    // A single layer, indexed in the rows of an exclusive arm. Its base
    // is the actual predecessor in this row's walk, not a gathered copy.
    Patch,
    Touched(Option<Rc<Data<'a>>>),
    Checked(bool),
    Results(Option<Rc<[bool]>>),
}

pub(crate) struct BatchEvent<'a> {
    pub(crate) slot: Slot,
    pub(crate) parents: SmallVec<[Slot; 4]>,
    pub(crate) rows: Rc<[usize]>,
    pub(crate) input: bool,
    pub(crate) joined_input: Option<Rc<Data<'a>>>,
    pub(crate) output: Option<Value<'a>>,
    pub(crate) ns: u64,
    pub(crate) facts: Facts<'a>,
    pub(crate) encoding: Encoding<'a>,
}

pub(crate) struct Asked<'x> {
    cell: OnceCell<Variable>,
    make: &'x dyn Fn() -> Variable,
}

impl<'x> Asked<'x> {
    pub(crate) fn new(make: &'x dyn Fn() -> Variable) -> Self {
        Self {
            cell: OnceCell::new(),
            make,
        }
    }

    pub(crate) fn get(&self) -> &Variable {
        self.cell.get_or_init(|| (self.make)())
    }
}

pub(crate) struct Traces<'a> {
    pub(crate) derived: bool,
    pub(crate) template: Arc<Template>,
    pub(crate) events: Vec<BatchEvent<'a>>,
    pub(crate) slots: usize,
    rows: usize,
    index: OnceCell<RowIndex>,
    plan: OnceCell<Box<Plan<'a>>>,
}

#[derive(Default)]
struct Reuse {
    texts: super::value::FastMap<Vec<u64>, Box<str>>,
    key: Vec<u64>,
    hits: u32,
    misses: u32,
    off: bool,
}

enum Body {
    Unknown,
    Rowwise,
    Text(Box<str>),
    Template(Box<[Box<str>]>),
}

enum Bodied {
    Dense(Vec<Body>),
    Sparse(super::value::FastMap<u64, Body>),
}

struct Keyer {
    facts: u64,
    columns: Vec<(Vec<u32>, u64)>,
    holes: Box<[usize]>,
    bodies: std::cell::RefCell<Bodied>,
}

impl Keyer {
    fn new(facts: u64, columns: Vec<(Vec<u32>, u64)>, weight: u64, holes: Box<[usize]>) -> Keyer {
        let bodies = match weight <= 1 << 12 {
            true => Bodied::Dense((0..weight).map(|_| Body::Unknown).collect()),
            false => Bodied::Sparse(Default::default()),
        };
        Keyer {
            facts,
            columns,
            holes,
            bodies: std::cell::RefCell::new(bodies),
        }
    }

    fn key(&self, fact: u64, position: usize) -> u64 {
        self.columns.iter().fold(fact, |key, (codes, weight)| {
            key + u64::from(codes[position]) * weight
        })
    }
}

#[derive(Default)]
struct Cache<'a> {
    head: usize,
    narrow: std::cell::Cell<(u32, u32)>,
    keyer: OnceCell<Option<Keyer>>,
    edits: OnceCell<Option<crate::compiled::graph::data::Edits<'a>>>,
    fielded: bool,
}

// Straight-line plans share one event order across all rows. Branches
// store only the visits that happened, in execution order. Use the same
// index for nested traces, encoding and row reuse.
enum RowIndex {
    All(usize),
    Selected {
        offsets: Vec<usize>,
        visits: Vec<(u32, u32)>,
    },
}

impl RowIndex {
    fn new(rows: usize, events: &[BatchEvent<'_>]) -> Self {
        if events
            .iter()
            .all(|e| e.rows.len() == rows && e.rows.iter().copied().eq(0..rows))
        {
            return Self::All(events.len());
        }
        let mut offsets = vec![0; rows + 1];
        for event in events {
            for &row in event.rows.iter().filter(|&&row| row < rows) {
                offsets[row] += 1;
            }
        }
        for row in 1..=rows {
            offsets[row] += offsets[row - 1];
        }
        // Consume each exclusive end backwards, leaving the start in place.
        let mut visits = vec![(0, 0); offsets[rows]];
        for (at, event) in events.iter().enumerate().rev() {
            for (position, &row) in event.rows.iter().enumerate().rev() {
                if row < rows {
                    offsets[row] -= 1;
                    visits[offsets[row]] = (at as u32, position as u32);
                }
            }
        }
        Self::Selected { offsets, visits }
    }

    fn row(
        &self,
        row: usize,
    ) -> impl DoubleEndedIterator<Item = (usize, usize)> + ExactSizeIterator + '_ {
        let range = match self {
            Self::All(len) => 0..*len,
            Self::Selected { offsets, .. } => offsets[row]..offsets[row + 1],
        };
        range.map(move |index| match self {
            Self::All(_) => (index, row),
            Self::Selected { visits, .. } => {
                let (at, position) = visits[index];
                (at as usize, position as usize)
            }
        })
    }
}

struct Plan<'a> {
    caches: Vec<Cache<'a>>,
    heads: String,
    keys: std::cell::RefCell<Keys>,
    walk: std::cell::RefCell<Walk>,
    reuse: std::cell::RefCell<Reuse>,
}

#[derive(Default)]
struct Walk {
    free: SmallVec<[(usize, bool); 8]>,
    places: Vec<Place>,
    touched: Vec<Slot>,
    retired: Vec<Place>,
}

#[derive(Clone, Default)]
struct Place {
    touched: bool,
    ran: Option<(u32, u32)>,
    value: Option<Variable>,
    input: Option<Variable>,
    pending: Option<SmallVec<[Slot; 4]>>,
    fields: SmallVec<[(Arc<str>, Option<Variable>); 2]>,
}

impl Walk {
    fn reset(&mut self, slots: usize) {
        self.free.clear();
        if self.places.len() != slots {
            self.touched.clear();
            self.places.clear();
            self.places.resize(slots, Place::default());
            return;
        }
        self.retired.clear();
        for slot in self.touched.drain(..) {
            self.retired
                .push(std::mem::take(&mut self.places[slot as usize]));
        }
    }

    fn place_mut(&mut self, slot: Slot) -> Option<&mut Place> {
        let place = self.places.get_mut(slot as usize)?;
        if !place.touched {
            place.touched = true;
            self.touched.push(slot);
        }
        Some(place)
    }

    fn ran(&self, slot: Slot) -> Option<(usize, usize)> {
        let (at, position) = self.places.get(slot as usize)?.ran?;
        Some((at as usize, position as usize))
    }

    fn input(&self, slot: Slot) -> Option<&Variable> {
        self.places.get(slot as usize)?.input.as_ref()
    }

    fn set_input(&mut self, slot: Slot, input: Variable) {
        if let Some(place) = self.place_mut(slot) {
            place.input = Some(input);
        }
    }

    fn set_pending(&mut self, slot: Slot, parents: SmallVec<[Slot; 4]>) {
        if let Some(place) = self.place_mut(slot) {
            place.pending = Some(parents);
        }
    }

    fn merged(&self, slot: Slot) -> bool {
        self.places
            .get(slot as usize)
            .is_some_and(|place| place.input.is_some() || place.pending.is_some())
    }

    fn pending(&self, slot: Slot) -> Option<&[Slot]> {
        let place = self.places.get(slot as usize)?;
        match place.input {
            Some(_) => None,
            None => place.pending.as_deref(),
        }
    }

    fn parent(&self, event: &BatchEvent<'_>) -> Option<Slot> {
        event
            .parents
            .iter()
            .find(|parent| self.ran(**parent).is_some())
            .copied()
    }

    fn parents(&self, event: &BatchEvent<'_>) -> SmallVec<[Slot; 4]> {
        event
            .parents
            .iter()
            .copied()
            .filter(|parent| self.ran(*parent).is_some())
            .collect()
    }
}

enum Join<'d, 'a> {
    Layers(SmallVec<[(&'d Layer<'a>, usize); 4]>, Variable),
    Rows(SmallVec<[Variable; 4]>),
}

const ABSENT: u32 = u32::MAX;

type Coded = (Vec<u32>, u32);

enum Joined {
    Ready(Variable),
    Deferred,
    Explicit,
}

fn field_of(value: &Variable, key: &str) -> Option<Option<Variable>> {
    match value {
        Variable::Object(map) => Some(map.borrow().get_str(key).cloned()),
        _ => None,
    }
}

// A union is independent of parent order when overlapping values are
// themselves disjoint objects. Null at a merged level deletes a key.
fn union(rows: &[Variable]) -> Option<Variable> {
    let (Variable::Object(first), rest) = rows.split_first()? else {
        return None;
    };
    let mut out = first.borrow().clone();
    if out.values().any(|v| matches!(v, Variable::Null)) {
        return None;
    }
    let mut shared: SmallVec<[(Symbol, SmallVec<[Variable; 4]>); 2]> = SmallVec::new();
    for row in rest {
        let Variable::Object(map) = row else {
            return None;
        };
        for (key, value) in map.borrow().iter() {
            if matches!(value, Variable::Null) {
                return None;
            }
            match out.get(key) {
                None => {
                    out.insert(key.clone(), value.clone());
                }
                Some(Variable::Object(_)) if !matches!(value, Variable::Object(_)) => return None,
                Some(existing @ Variable::Object(_)) => {
                    match shared.iter_mut().find(|(name, _)| name == key) {
                        Some((_, values)) => values.push(value.clone()),
                        None => {
                            let values = SmallVec::from_iter([existing.clone(), value.clone()]);
                            shared.push((key.clone(), values));
                        }
                    }
                }
                Some(_) => return None,
            }
        }
    }
    for (key, values) in shared {
        let merged = union(&values)?;
        *out.get_mut(&key)? = merged;
    }
    Some(Variable::from_object(out))
}

fn holds(value: &Variable, key: &str) -> Option<bool> {
    match value {
        Variable::Object(map) => Some(map.borrow().contains_key_str(key)),
        _ => None,
    }
}

impl<'a> Traces<'a> {
    pub(crate) fn new(template: Arc<Template>, slots: usize, rows: usize) -> Self {
        Self {
            derived: false,
            template,
            events: Vec::new(),
            slots,
            rows,
            index: OnceCell::new(),
            plan: OnceCell::new(),
        }
    }

    pub(crate) fn rows(&self) -> usize {
        self.rows
    }

    fn index(&self) -> &RowIndex {
        self.index
            .get_or_init(|| RowIndex::new(self.rows, &self.events))
    }

    pub(crate) fn level(&self, row: usize) -> Level {
        self.build_level(row, &mut vec![None; self.slots])
    }

    pub(crate) fn levels(&self) -> impl Iterator<Item = Level> + use<'_, 'a> {
        let mut outputs = vec![None; self.slots];
        (0..self.rows).map(move |row| {
            outputs.fill(None);
            self.build_level(row, &mut outputs)
        })
    }

    fn build_level(&self, row: usize, outputs: &mut [Option<usize>]) -> Level {
        let visits = self.index().row(row);
        let mut level = Level::with_capacity(self.template.clone(), visits.len());
        for (index, position) in visits {
            let event = &self.events[index];
            let parents: SmallVec<[Slot; 4]> = event
                .parents
                .iter()
                .copied()
                .filter(|p| outputs.get(*p as usize).is_some_and(Option::is_some))
                .collect();
            let merged = if !event.input
                && event.output.is_some()
                && !matches!(&event.encoding, Encoding::Touched(Some(_)))
            {
                Variable::Null
            } else {
                event.input_projection(
                    position,
                    crate::compiled::merge::merge_values(parents.iter().filter_map(|p| {
                        let at = outputs[*p as usize]?;
                        Some(&level.records[at].output)
                    })),
                )
            };
            let output = match (&event.output, &event.encoding) {
                (Some(Value::Data(data)), Encoding::Patch) => {
                    merged.clone().patch_value(&data.materialize_row(position))
                }
                (Some(Value::Data(data)), Encoding::Touched(Some(input))) => data
                    .extends(input)
                    .and_then(|layer| Data::apply(layer, position, &merged))
                    .unwrap_or_else(|| data.materialize_row(position)),
                (Some(value), _) => value.row(position),
                (None, _) => merged.clone(),
            };
            let input = if event.input { merged } else { Variable::Null };
            let fact = event.facts.at(position);
            level.push(Record {
                slot: event.slot,
                parents,
                input,
                output,
                ns: event.ns,
                fact,
            });
            if let Some(slot) = outputs.get_mut(event.slot as usize) {
                *slot = Some(level.records.len() - 1);
            }
        }
        level
    }
}

impl BatchEvent<'_> {
    fn input_projection(&self, position: usize, projected: Variable) -> Variable {
        let Some(joined) = &self.joined_input else {
            return projected;
        };
        // Keep a compact reference to the parent when it is exact. A shared
        // null field can be lost if the projections were merged as patches.
        let actual = joined.materialize_row(position);
        if super::native::veq(&actual, &projected) {
            projected
        } else {
            actual
        }
    }

    fn container(&self, position: usize) -> bool {
        match &self.output {
            None => true,
            Some(Value::Null) => false,
            Some(Value::Data(data)) => data.container(position),
        }
    }
}

impl<'a> Traces<'a> {
    fn plan(&self) -> &Plan<'a> {
        self.plan.get_or_init(|| {
            let mut heads = String::with_capacity(self.events.len() * 96);
            let writer = RowWriter::new(&self.template);
            let mut caches = Vec::with_capacity(self.events.len());
            for event in &self.events {
                caches.push(Cache {
                    head: heads.len(),
                    ..Cache::default()
                });
                writer.head(event.slot, event.ns, &mut heads);
            }
            let mut rowed = false;
            for (at, event) in self.events.iter().enumerate().rev() {
                caches[at].fielded = !rowed;
                rowed |= self.rowed(event);
            }
            Box::new(Plan {
                caches,
                heads,
                keys: Default::default(),
                walk: Default::default(),
                reuse: Default::default(),
            })
        })
    }

    fn rowed(&self, event: &BatchEvent<'a>) -> bool {
        let generic = match &event.facts {
            Facts::Rows(facts) => facts.iter().any(|fact| {
                matches!(
                    fact,
                    Fact::Data(_) | Fact::Sub { .. } | Fact::Items(_) | Fact::Branches(_)
                )
            }),
            _ => false,
        };
        generic
            || !self
                .template
                .node(event.slot)
                .is_some_and(|node| node.structural)
            || event.input && event.parents.len() > 1 && !self.joinable(event)
            || match &event.encoding {
                Encoding::Checked(_) => true,
                Encoding::Request => !self.derived,
                _ => false,
            }
    }

    fn edited<'p>(
        &'p self,
        plan: &'p Plan<'a>,
        at: usize,
    ) -> Option<(
        &'p Data<'a>,
        &'p Data<'a>,
        &'p crate::compiled::graph::data::Edits<'a>,
    )> {
        let event = &self.events[at];
        let (Some(Value::Data(after)), Encoding::Touched(Some(input))) =
            (&event.output, &event.encoding)
        else {
            return None;
        };
        let edits = plan.caches[at].edits.get_or_init(|| {
            let keys = self.template.touched(event.slot)?;
            after.edits(input, keys, super::core::escape_seg)
        });
        Some((input, after, edits.as_ref()?))
    }

    fn fact(&self, at: usize, position: usize) -> Option<u64> {
        match &self.events[at].facts {
            Facts::None => Some(0),
            Facts::First(rules) => Some(
                rules
                    .get(position)
                    .copied()
                    .flatten()
                    .map_or(0, |rule| u64::from(rule) + 1),
            ),
            Facts::Rows(facts) => match facts.get(position) {
                Some(Fact::None) => Some(0),
                Some(Fact::Hit(rule)) => Some(u64::from(*rule) + 1),
                _ => None,
            },
            Facts::Results(_) => match &self.events[at].encoding {
                Encoding::Results(complete) => complete
                    .as_ref()
                    .is_none_or(|complete| complete.get(position) == Some(&true))
                    .then_some(0),
                Encoding::Touched(_) => Some(0),
                _ => None,
            },
            _ => None,
        }
    }

    fn hole(cols: &Cols<'a>, index: usize, position: usize, touched: bool) -> u32 {
        let kind = |leaf: &crate::compiled::leaf::Leaf<'_>, row: usize| -> u32 {
            if leaf.scalar() {
                return u32::from(leaf.null(row));
            }
            if leaf.listed(row).is_some() {
                return 3;
            }
            match leaf.get(row) {
                Variable::Null => 1,
                Variable::Bool(_) | Variable::Number(_) | Variable::String(_) => 0,
                value @ (Variable::Array(_) | Variable::Object(_)) => {
                    let free = !touched || super::rows::null_free(&value);
                    2 + u32::from(RowWriter::referable(&value) || !free)
                }
                Variable::Dynamic(_) => 3,
            }
        };
        match cols {
            Cols::Owned(leaves) => kind(&leaves[index], position),
            Cols::Lazy(leaves, rows) => {
                let row = rows.as_ref().map_or(position, |rows| rows[position]);
                let (leaf, present) = &leaves[index];
                match present
                    .as_ref()
                    .is_some_and(|present| !crate::compiled::leaf::Bits::get(present, row))
                {
                    true => 1,
                    false => kind(leaf, row),
                }
            }
            Cols::Rows(..) => 3,
        }
    }

    fn result_columns(
        cols: &Cols<'a>,
        positions: usize,
        touched: bool,
    ) -> Option<(Vec<Coded>, Vec<usize>)> {
        use crate::compiled::graph::data::Cell;
        let sample = positions.min(64);
        let mut cells: Vec<Vec<Cell>> = vec![Vec::with_capacity(sample); cols.len()];
        let mut fits = vec![(true, true); sample];
        let mut holes: Vec<usize> = Vec::new();
        for chunk in [0..sample.min(8), sample.min(8)..sample] {
            for (index, column) in cells.iter_mut().enumerate() {
                for position in chunk.clone() {
                    let value = cols.get(index, position);
                    let cell = Cell::of(&value)?;
                    let fit = &mut fits[position];
                    if cell == Cell::Container {
                        fit.0 &= !RowWriter::referable(&value);
                        if !holes.contains(&index) {
                            holes.push(index);
                        }
                    }
                    if touched {
                        fit.1 &= super::rows::null_free(&value);
                    }
                    column.push(cell);
                }
            }
            if !holes.is_empty() && Self::unfit(&fits[..chunk.end]) {
                return None;
            }
        }
        holes.sort_unstable();
        let distinct: Vec<usize> = cells
            .iter()
            .map(|column| {
                column
                    .iter()
                    .collect::<std::collections::HashSet<&Cell, ahash::RandomState>>()
                    .len()
            })
            .collect();
        loop {
            let tuples: std::collections::HashSet<Vec<&Cell>, ahash::RandomState> = (0..sample)
                .map(|position| {
                    (0..cols.len())
                        .filter(|index| !holes.contains(index))
                        .map(|index| &cells[index][position])
                        .collect()
                })
                .collect();
            if tuples.len() * 2 <= sample.max(2) {
                break;
            }
            let Some(widest) = (0..cols.len())
                .filter(|index| !holes.contains(index))
                .max_by_key(|index| (distinct[*index], std::cmp::Reverse(*index)))
            else {
                break;
            };
            holes.push(widest);
        }
        if !holes.is_empty() && Self::unfit(&fits) {
            return None;
        }
        let hole = |index: usize| -> Coded {
            let scalar = match cols {
                Cols::Owned(leaves) => leaves[index]
                    .scalar()
                    .then(|| (leaves[index].valued(positions), None)),
                Cols::Lazy(leaves, rows) => {
                    let (leaf, present) = &leaves[index];
                    leaf.scalar().then(|| {
                        let valued = match rows {
                            Some(_) => leaf.valued(leaf.len()),
                            None => leaf.valued(positions),
                        };
                        (valued, Some((present.clone(), rows.clone())))
                    })
                }
                Cols::Rows(..) => None,
            };
            let codes = match scalar {
                Some((valued, lazy)) => (0..positions)
                    .map(|position| {
                        let row = match &lazy {
                            Some((_, Some(rows))) => rows[position],
                            _ => position,
                        };
                        let absent = matches!(&lazy, Some((Some(present), _)) if !crate::compiled::leaf::Bits::get(present, row));
                        u32::from(absent || !crate::compiled::leaf::Bits::get(&valued, row))
                    })
                    .collect(),
                None => (0..positions)
                    .map(|position| Self::hole(cols, index, position, touched))
                    .collect(),
            };
            (codes, 4)
        };
        let columns: Vec<Coded> = match cols {
            Cols::Owned(leaves) => leaves
                .iter()
                .enumerate()
                .map(|(index, leaf)| match holes.contains(&index) {
                    true => hole(index),
                    false => leaf.codes(positions),
                })
                .collect(),
            Cols::Rows(..) => return None,
            Cols::Lazy(leaves, rows) => leaves
                .iter()
                .enumerate()
                .map(|(index, (leaf, present))| {
                    if holes.contains(&index) {
                        return hole(index);
                    }
                    let (codes, card) = match rows {
                        Some(_) => leaf.codes(leaf.len()),
                        None => leaf.codes(positions),
                    };
                    let codes = (0..positions)
                        .map(|position| {
                            let row = rows.as_ref().map_or(position, |rows| rows[position]);
                            match present.as_ref().is_some_and(|present| {
                                !crate::compiled::leaf::Bits::get(present, row)
                            }) {
                                true => card,
                                false => codes[row],
                            }
                        })
                        .collect();
                    (codes, card + 1)
                })
                .collect(),
        };
        Some((columns, holes))
    }

    fn unfit(fits: &[(bool, bool)]) -> bool {
        fits.iter().filter(|(plain, free)| *plain && *free).count() * 2 < fits.len()
    }

    fn template(
        &self,
        at: usize,
        holes: &[usize],
        writer: &RowWriter<'_>,
        position: usize,
        start: usize,
        out: &str,
    ) -> Body {
        let event = &self.events[at];
        let Facts::Results((keys, cols)) = &event.facts else {
            return Body::Rowwise;
        };
        let Some(sorted) = &keys.sorted else {
            return Body::Rowwise;
        };
        let mut results = String::from(",\"results\":{");
        let mut spans = Vec::with_capacity(holes.len());
        for (index, label) in sorted.iter() {
            results.push_str(label);
            let from = results.len();
            writer.put(&cols.get(*index as usize, position), &mut results);
            if holes.contains(&(*index as usize)) {
                spans.push((from, results.len()));
            }
        }
        results.push('}');
        if let Some(suffix) = self
            .template
            .node(event.slot)
            .and_then(|node| node.results_at.as_deref())
        {
            results.push_str(suffix);
        }
        let body = &out[start..];
        let Some(prefix) = body.strip_suffix(results.as_str()) else {
            return Body::Rowwise;
        };
        let base = prefix.len();
        let mut parts: Vec<Box<str>> = Vec::with_capacity(holes.len() + 1);
        let mut cursor = 0;
        for (from, to) in spans {
            parts.push(body[cursor..base + from].into());
            cursor = base + to;
        }
        parts.push(body[cursor..].into());
        Body::Template(parts.into())
    }

    fn exact(
        &self,
        plan: &Plan<'a>,
        at: usize,
        position: usize,
        walk: &Walk,
        key: &mut Keys,
        holes: &[usize],
    ) -> bool {
        let event = &self.events[at];
        if let (Encoding::Checked(false), Some(Value::Data(after))) =
            (&event.encoding, &event.output)
        {
            return after.whole_exact(position)
                && !RowWriter::referable(&after.materialize_row(position));
        }
        let Facts::Results((_, cols)) = &event.facts else {
            return self.keyed(plan, at, position, walk, key);
        };
        if !Self::results_exact(cols, position, holes) {
            return false;
        }
        if !holes.is_empty() {
            return holes.iter().all(|hole| {
                let touched = matches!(event.encoding, Encoding::Touched(_));
                Self::hole(cols, *hole, position, touched) < 3
            }) && match &event.encoding {
                Encoding::Results(_) => true,
                Encoding::Touched(_) => {
                    (0..cols.len()).all(|index| super::rows::null_free(&cols.get(index, position)))
                }
                _ => false,
            };
        }
        match &event.encoding {
            Encoding::Results(_) => true,
            _ => match self.edited(plan, at) {
                Some((input, after, edits)) if !walk.merged(event.slot) => {
                    key.words.clear();
                    after.edit_key(input, edits, position, key)
                }
                _ => false,
            },
        }
    }

    fn results_exact(cols: &Cols<'a>, position: usize, holes: &[usize]) -> bool {
        let exact = |leaf: &crate::compiled::leaf::Leaf<'_>, row: usize, index: usize| {
            if holes.contains(&index) {
                return true;
            }
            if leaf.listed(row).is_some() {
                return false;
            }
            match cols.get(index, position) {
                Variable::Dynamic(_) => false,
                value @ (Variable::Array(_) | Variable::Object(_)) => {
                    leaf.literal(row).is_some_and(|(_, _, container)| container)
                        && !RowWriter::referable(&value)
                }
                _ => true,
            }
        };
        match cols {
            Cols::Owned(leaves) => leaves
                .iter()
                .enumerate()
                .all(|(index, leaf)| exact(leaf, position, index)),
            Cols::Lazy(leaves, rows) => {
                let row = rows.as_ref().map_or(position, |rows| rows[position]);
                leaves
                    .iter()
                    .enumerate()
                    .all(|(index, (leaf, _))| exact(leaf, row, index))
            }
            Cols::Rows(..) => false,
        }
    }

    fn keyer<'p>(&self, plan: &'p Plan<'a>, at: usize) -> Option<&'p Keyer> {
        // A body cache cannot get a hit with just one observation.
        if self.events[at].rows.len() < 2 {
            return None;
        }
        plan.caches[at]
            .keyer
            .get_or_init(|| {
                let keyer = self.built(plan, at)?;
                let positions = self.events[at].rows.len();
                let mut seen: super::value::FastMap<u64, ()> =
                    super::value::FastMap::with_capacity_and_hasher(positions, Default::default());
                let mut count = 0usize;
                for position in 0..positions {
                    if let Some(fact) = self.fact(at, position).filter(|fact| *fact < keyer.facts) {
                        count += 1;
                        seen.insert(keyer.key(fact, position), ());
                    }
                }
                (seen.len() * 4 <= count * 3).then_some(keyer)
            })
            .as_ref()
    }

    fn built(&self, plan: &Plan<'a>, at: usize) -> Option<Keyer> {
        let event = &self.events[at];
        let mut columns = Vec::new();
        let mut weight = 1u64;
        if let Facts::Results((keys, cols)) = &event.facts {
            keys.sorted.as_ref()?;
            let edited = match &event.encoding {
                Encoding::Results(_) => None,
                Encoding::Touched(_) => Some(self.edited(plan, at)?),
                _ => return None,
            };
            let (mut keyed, holes) =
                Self::result_columns(cols, event.rows.len(), edited.is_some())?;
            let holes: Box<[usize]> = match holes.is_empty() {
                true => Box::default(),
                false => keys
                    .sorted
                    .as_ref()?
                    .iter()
                    .map(|(index, _)| *index as usize)
                    .filter(|index| holes.contains(index))
                    .collect(),
            };
            if let (Some((input, after, edits)), true) = (edited, holes.is_empty()) {
                keyed.extend(after.key_columns(input, edits)?);
            }
            for (codes, card) in keyed {
                columns.push((codes, weight));
                weight = weight.checked_mul(u64::from(card))?;
            }
            return Some(Keyer::new(1, columns, weight, holes));
        }
        let facts = match &event.facts {
            Facts::None => 1,
            Facts::First(rules) => rules
                .iter()
                .flatten()
                .max()
                .map_or(1, |rule| u64::from(*rule) + 2),
            Facts::Rows(facts) => facts
                .iter()
                .filter_map(|fact| match fact {
                    Fact::Hit(rule) => Some(u64::from(*rule) + 2),
                    _ => None,
                })
                .max()
                .unwrap_or(1),
            _ => return None,
        };
        weight = facts;
        let keyed = match (&event.encoding, &event.output) {
            (Encoding::Checked(false), Some(Value::Data(after))) => after.whole_columns()?,
            _ => {
                let (input, after, edits) = self.edited(plan, at)?;
                after.key_columns(input, edits)?
            }
        };
        for (codes, card) in keyed {
            columns.push((codes, weight));
            weight = weight.checked_mul(u64::from(card))?;
        }
        Some(Keyer::new(facts, columns, weight, Box::default()))
    }

    fn follows(listing: &crate::compiled::leaf::Listing<'_>, a: usize, b: usize) -> bool {
        let nulled = |item| {
            listing
                .nulled
                .is_some_and(|nulled| crate::compiled::leaf::Bits::get(nulled, item))
        };
        match (nulled(a), nulled(b)) {
            (true, true) => return true,
            (false, false) => {}
            _ => return false,
        }
        listing.fields.iter().all(|(_, present, column, kind)| {
            match (
                crate::compiled::leaf::Bits::get(present, a),
                crate::compiled::leaf::Bits::get(present, b),
            ) {
                (false, false) => true,
                (true, true) => match (column.valid(a), column.valid(b)) {
                    (false, false) => true,
                    (true, true) => match kind {
                        0 => match (column.text(a), column.text(b)) {
                            (Some(x), Some(y)) => x == y,
                            _ => true,
                        },
                        1 => true,
                        _ => match (column.boolean(a), column.boolean(b)) {
                            (Some(x), Some(y)) => x == y,
                            _ => true,
                        },
                    },
                    _ => false,
                },
                _ => false,
            }
        })
    }

    fn cell(
        column: &zen_expression::lane::Column<'_>,
        kind: u8,
        item: usize,
        text: &mut String,
        mark: &mut u64,
    ) -> bool {
        if !column.valid(item) {
            return false;
        }
        match kind {
            0 => match column.text(item) {
                Some(value) => {
                    super::value::write_str(value, text);
                    true
                }
                None => false,
            },
            1 => match column.number(item) {
                Some(number) => {
                    *mark = mark
                        .wrapping_mul(31)
                        .wrapping_add(u64::from(number.scale()));
                    super::value::write_num(&number, text);
                    true
                }
                None => false,
            },
            _ => match column.boolean(item) {
                Some(flag) => {
                    text.push_str(match flag {
                        true => "true",
                        false => "false",
                    });
                    true
                }
                None => false,
            },
        }
    }

    fn packed(&self, at: usize, start: u32, count: u32) -> Option<bool> {
        let Facts::Loop(_, inner) = &self.events[at].facts else {
            return None;
        };
        let Facts::Results((keys, leaves)) = inner.as_ref() else {
            return None;
        };
        if count == 0 || keys.keys.iter().any(|key| key.starts_with('$')) {
            return None;
        }
        let columns: SmallVec<[(zen_expression::lane::Column<'_>, u8); 8]> = keys
            .sorted
            .as_ref()?
            .iter()
            .map(|(k, _)| leaves.plain(*k as usize))
            .collect::<Option<_>>()?;
        let nulls = (start as usize..(start + count) as usize).any(|item| {
            columns.iter().any(|(column, kind)| {
                !column.valid(item)
                    || match kind {
                        0 => column.text(item).is_none(),
                        1 => column.number(item).is_none(),
                        _ => column.boolean(item).is_none(),
                    }
            })
        });
        Some(nulls)
    }

    fn listed(
        &self,
        walk: &Walk,
        parents: &[Slot],
        leaf: &crate::compiled::leaf::Leaf<'a>,
        row: usize,
    ) -> Option<(String, bool)> {
        let (records, at) = leaf.listed(row)?;
        let (start, end) = records.range(at)?;
        if end - start >= 8 {
            let mut inspected = true;
            for parent in parents {
                let (event, position) = walk.ran(*parent)?;
                let keys = match &self.events[event].output {
                    Some(Value::Data(data)) => data.lists(position, records.id(), at),
                    _ => None,
                };
                match keys.as_deref() {
                    None => inspected = false,
                    Some([]) => {}
                    Some([key]) if inspected || records.unexposed() => {
                        let mut path = self.template.node(*parent)?.source.clone();
                        super::core::escape_seg(key, &mut path);
                        let mut text = String::from("{\"$ref\":");
                        super::value::write_str(&path, &mut text);
                        text.push('}');
                        let listing = records.listing()?;
                        let free = (start..end).all(|item| {
                            !listing.nulled.is_some_and(|nulled| {
                                crate::compiled::leaf::Bits::get(nulled, item)
                            }) && listing.fields.iter().all(|(_, present, column, _)| {
                                !crate::compiled::leaf::Bits::get(present, item)
                                    || !crate::compiled::leaf::ColumnBuilder::null_at(column, item)
                            })
                        });
                        return Some((text, free));
                    }
                    Some(_) => return None,
                }
            }
            if !inspected && !records.unexposed() {
                return None;
            }
        }
        let listing = records.listing()?;
        if records.layout.is_some() {
            use crate::compiled::leaf::Bits;
            let [(path, present, column, 1)] = listing.fields.as_slice() else {
                return None;
            };
            if end - start < super::core::PACK_MIN {
                return None;
            }
            let mut ints = Vec::with_capacity(end - start);
            for item in start..end {
                if listing.nulled.is_some_and(|mask| Bits::get(mask, item))
                    || !Bits::get(present, item)
                    || !column.valid(item)
                {
                    return None;
                }
                let number = column.number(item)?;
                if number.scale() != 0 {
                    return None;
                }
                ints.push(i64::try_from(number.mantissa()).ok()?);
            }
            return Some((super::rows::integer_records(path, &ints)?, true));
        }
        if end - start >= 4 && (start..end - 1).any(|item| Self::follows(&listing, item, item + 1))
        {
            return None;
        }
        let labels: SmallVec<[String; 8]> = listing
            .fields
            .iter()
            .map(|(key, ..)| {
                let mut text = String::new();
                super::value::write_str(key, &mut text);
                text.push(':');
                text
            })
            .collect();
        let count = end - start;
        let mut text = String::with_capacity(count * 48);
        let mut ends: Vec<u32> = Vec::with_capacity(count);
        let mut marks: Vec<u64> = Vec::with_capacity(count);
        let mut free = true;
        for item in start..end {
            let mut mark = 0u64;
            if listing
                .nulled
                .is_some_and(|nulled| crate::compiled::leaf::Bits::get(nulled, item))
            {
                free = false;
                text.push_str("null");
                ends.push(text.len() as u32);
                marks.push(u64::MAX);
                continue;
            }
            text.push('{');
            let mut any = false;
            for ((_, present, column, kind), label) in listing.fields.iter().zip(labels.iter()) {
                if !crate::compiled::leaf::Bits::get(present, item) {
                    mark = mark.wrapping_mul(31).wrapping_add(254);
                    continue;
                }
                if any {
                    text.push(',');
                }
                any = true;
                text.push_str(label);
                if !Self::cell(column, *kind, item, &mut text, &mut mark) {
                    free = false;
                    text.push_str("null");
                    mark = mark.wrapping_mul(31).wrapping_add(255);
                }
            }
            text.push('}');
            ends.push(text.len() as u32);
            marks.push(mark);
        }
        let mut out = String::with_capacity(text.len() + 16);
        super::rows::list_texts(&text, &ends, &marks, &mut out);
        Some((out, free))
    }

    fn keyed(
        &self,
        plan: &Plan<'a>,
        at: usize,
        position: usize,
        walk: &Walk,
        key: &mut Keys,
    ) -> bool {
        let event = &self.events[at];
        let Some((input, after, edits)) = self.edited(plan, at) else {
            return false;
        };
        if walk.merged(event.slot) {
            return false;
        }
        key.words.clear();
        match &event.facts {
            Facts::None => key.mark(10),
            Facts::First(rules) => match rules.get(position).copied().flatten() {
                Some(rule) => {
                    key.mark(11);
                    key.mark(u64::from(rule));
                }
                None => key.mark(12),
            },
            Facts::Rows(facts) => match facts.get(position) {
                Some(Fact::None) => key.mark(13),
                Some(Fact::Hit(rule)) => {
                    key.mark(14);
                    key.mark(u64::from(*rule));
                }
                _ => return false,
            },
            _ => return false,
        }
        after.edit_key(input, edits, position, key)
    }

    fn value(&self, walk: &mut Walk, slot: Slot) -> Option<Variable> {
        if let Some(value) = &walk.places.get(slot as usize)?.value {
            return Some(value.clone());
        }
        let (at, position) = walk.ran(slot)?;
        let event = &self.events[at];
        let value = match &event.output {
            Some(Value::Data(data)) => {
                let parent = walk.parent(event);
                self.layered(walk, slot, event, data, position, parent)
                    .unwrap_or_else(|| data.materialize_row(position))
            }
            Some(Value::Null) => Variable::Null,
            None => match self.input_of(walk, slot) {
                Some(merged) => merged,
                None => {
                    let parent = walk.parent(event)?;
                    self.value(walk, parent)?
                }
            },
        };
        if let Some(place) = walk.place_mut(slot) {
            place.value = Some(value.clone());
        }
        Some(value)
    }

    fn own_layer<'d>(
        &'d self,
        walk: &Walk,
        slot: Slot,
        event: &'d BatchEvent<'a>,
        data: &'d Data<'a>,
        position: usize,
        parent: Option<Slot>,
    ) -> Option<&'d Layer<'a>> {
        match &event.encoding {
            Encoding::Patch => data.sole(position),
            Encoding::Touched(input) => data.extends(input.as_deref()?),
            _ => {
                let (at, at_position) = walk.ran(parent?)?;
                if at_position != position || walk.merged(slot) {
                    return None;
                }
                match &self.events[at].output {
                    Some(Value::Data(input)) => data.extends(input),
                    _ => None,
                }
            }
        }
    }

    fn layered(
        &self,
        walk: &mut Walk,
        slot: Slot,
        event: &BatchEvent<'a>,
        data: &Data<'a>,
        position: usize,
        parent: Option<Slot>,
    ) -> Option<Variable> {
        if let Some(value) = data.stored(position) {
            return Some(value);
        }
        let layer = self.own_layer(walk, slot, event, data, position, parent)?;
        let before = match self.input_of(walk, slot) {
            Some(merged) => merged,
            None => self.value(walk, parent?)?,
        };
        Data::apply(layer, position, &before)
    }

    fn field(&self, walk: &mut Walk, slot: Slot, key: &Arc<str>) -> Option<Option<Variable>> {
        let place = walk.places.get(slot as usize)?;
        if let Some(value) = &place.value {
            return field_of(value, key);
        }
        if let Some((_, found)) = place.fields.iter().find(|(name, _)| name == key) {
            return Some(found.clone());
        }
        let found = self.read_field(walk, slot, key)?;
        if let Some(place) = walk.place_mut(slot) {
            place.fields.push((key.clone(), found.clone()));
        }
        Some(found)
    }

    fn read_field(&self, walk: &mut Walk, slot: Slot, key: &Arc<str>) -> Option<Option<Variable>> {
        let (at, position) = walk.ran(slot)?;
        let event = &self.events[at];
        let parent = walk.parent(event);
        match &event.output {
            Some(Value::Data(data)) => {
                if let Some(value) = data.stored(position) {
                    return field_of(&value, key);
                }
                match self.own_layer(walk, slot, event, data, position, parent) {
                    Some(layer) if self.input_object(walk, slot, parent) == Some(true) => {
                        layer.put_with(position, key, || self.input_key(walk, slot, parent, key))
                    }
                    _ => data.key(position, key),
                }
            }
            Some(Value::Null) => None,
            None => self.input_key(walk, slot, parent, key),
        }
    }

    fn input_key(
        &self,
        walk: &mut Walk,
        slot: Slot,
        parent: Option<Slot>,
        key: &Arc<str>,
    ) -> Option<Option<Variable>> {
        match self.input_of(walk, slot) {
            Some(merged) => field_of(&merged, key),
            None => self.field(walk, parent?, key),
        }
    }

    fn row_object(&self, walk: &Walk, slot: Slot) -> Option<bool> {
        let place = walk.places.get(slot as usize)?;
        if let Some(value) = &place.value {
            return Some(matches!(value, Variable::Object(_)));
        }
        if !place.fields.is_empty() {
            return Some(true);
        }
        let (at, position) = walk.ran(slot)?;
        let event = &self.events[at];
        match &event.output {
            Some(Value::Data(data)) => Some(data.object(position)),
            Some(Value::Null) => Some(false),
            None => self.input_object(walk, slot, walk.parent(event)),
        }
    }

    fn input_object(&self, walk: &Walk, slot: Slot, parent: Option<Slot>) -> Option<bool> {
        if walk.pending(slot).is_some() {
            return Some(true);
        }
        match walk.input(slot) {
            Some(value) => Some(matches!(value, Variable::Object(_))),
            None => self.row_object(walk, parent?),
        }
    }

    fn exists(&self, walk: &Walk, slot: Slot, key: &str) -> Option<bool> {
        let place = walk.places.get(slot as usize)?;
        if let Some(value) = &place.value {
            return holds(value, key);
        }
        if let Some((_, found)) = place.fields.iter().find(|(name, _)| &**name == key) {
            return Some(found.is_some());
        }
        let (at, position) = walk.ran(slot)?;
        let event = &self.events[at];
        let parent = walk.parent(event);
        match &event.output {
            Some(Value::Data(data)) => {
                match self.own_layer(walk, slot, event, data, position, parent) {
                    Some(layer) if self.input_object(walk, slot, parent) == Some(true) => {
                        match layer.sets_key(position, key) {
                            Some(set) => Some(set),
                            None => self.input_exists(walk, slot, parent, key),
                        }
                    }
                    _ => data.has_key(position, key),
                }
            }
            Some(Value::Null) => None,
            None => self.input_exists(walk, slot, parent, key),
        }
    }

    fn input_exists(
        &self,
        walk: &Walk,
        slot: Slot,
        parent: Option<Slot>,
        key: &str,
    ) -> Option<bool> {
        if let Some(parents) = walk.pending(slot) {
            let mut absent = true;
            for parent in parents {
                match self.exists(walk, *parent, key) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => absent = false,
                }
            }
            return absent.then_some(false);
        }
        match walk.input(slot) {
            Some(merged) => holds(merged, key),
            None => self.exists(walk, parent?, key),
        }
    }

    fn joinable(&self, event: &BatchEvent<'a>) -> bool {
        let mut common: Option<Slot> = None;
        event.parents.iter().all(|parent| {
            self.events
                .iter()
                .filter(|other| other.slot == *parent)
                .all(|other| match (&other.encoding, other.parents.as_slice()) {
                    (Encoding::Touched(Some(_)), [single]) => {
                        *common.get_or_insert(*single) == *single
                    }
                    _ => false,
                })
        })
    }

    fn gather<'d>(&'d self, walk: &mut Walk, parents: &[Slot]) -> Option<Join<'d, 'a>> {
        let mut common: Option<Option<Slot>> = None;
        let mut layers: SmallVec<[(&'d Layer<'a>, usize); 4]> = SmallVec::new();
        let mut rows: SmallVec<[Variable; 4]> = SmallVec::new();
        for &slot in parents {
            let (at, position) = walk.ran(slot)?;
            let event = &self.events[at];
            let Some(Value::Data(data)) = &event.output else {
                return None;
            };
            if let Some(row) = data.stored(position) {
                rows.push(row);
                continue;
            }
            if walk.merged(slot) {
                return None;
            }
            let (layer, base) = match data.sole(position) {
                Some(layer) => (layer, None),
                None => {
                    let parent = walk.parent(event)?;
                    let layer = self.own_layer(walk, slot, event, data, position, Some(parent))?;
                    (layer, Some(parent))
                }
            };
            if *common.get_or_insert(base) != base {
                return None;
            }
            layers.push((layer, position));
        }
        match (layers.is_empty(), rows.is_empty()) {
            (true, false) => Some(Join::Rows(rows)),
            (false, true) => {
                let base = match common? {
                    Some(parent) => self.value(walk, parent)?,
                    None => Variable::empty_object(),
                };
                Some(Join::Layers(layers, base))
            }
            _ => None,
        }
    }

    fn joins(&self, walk: &mut Walk, parents: &[Slot]) -> Option<Joined> {
        match self.gather(walk, parents)? {
            Join::Rows(rows) => union(&rows).map(Joined::Ready),
            Join::Layers(layers, base) => {
                for (index, (layer, position)) in layers.iter().enumerate() {
                    if !layer.null_free(*position)
                        || layers[index + 1..]
                            .iter()
                            .any(|(other, _)| layer.overlaps(other))
                    {
                        return None;
                    }
                }
                let Variable::Object(map) = &base else {
                    return None;
                };
                let map = map.borrow();
                if layers
                    .iter()
                    .any(|(layer, _)| layer.tops().any(|top| map.contains_key(top)))
                {
                    return None;
                }
                let nulled = map.values().any(|value| matches!(value, Variable::Null));
                Some(if nulled {
                    Joined::Explicit
                } else {
                    Joined::Deferred
                })
            }
        }
    }

    fn joined(&self, walk: &mut Walk, parents: &[Slot]) -> Option<Variable> {
        match self.gather(walk, parents)? {
            Join::Layers(layers, mut merged) => {
                for (layer, position) in &layers {
                    merged = Data::apply(layer, *position, &merged)?;
                }
                Some(merged)
            }
            Join::Rows(rows) => union(&rows),
        }
    }

    fn input_of(&self, walk: &mut Walk, slot: Slot) -> Option<Variable> {
        if let Some(input) = walk.input(slot) {
            return Some(input.clone());
        }
        let parents: SmallVec<[Slot; 4]> = walk.pending(slot)?.iter().copied().collect();
        let merged = self.joined(walk, &parents)?;
        walk.set_input(slot, merged.clone());
        Some(merged)
    }

    fn adds_key(&self, walk: &Walk, open: &[Slot], target: &Variable) -> bool {
        let Variable::Object(target) = target else {
            return false;
        };
        let target = target.borrow();
        open.iter()
            .all(|slot| self.row_object(walk, *slot) == Some(true))
            && open.iter().any(|&slot| {
                let Some((at, position)) = walk.ran(slot) else {
                    return false;
                };
                let event = &self.events[at];
                let Some(Value::Data(data)) = &event.output else {
                    return false;
                };
                if data.stored(position).is_some() {
                    return false;
                }
                let Some(layer) =
                    self.own_layer(walk, slot, event, data, position, walk.parent(event))
                else {
                    return false;
                };
                layer.tops().any(|top| {
                    !target.contains_key(top) && self.exists(walk, slot, top) == Some(true)
                })
            })
    }

    fn merged(&self, walk: &mut Walk, parents: &[Slot]) -> Option<Variable> {
        let (first, rest) = parents.split_first()?;
        let mut merged = self.value(walk, *first)?;
        if !matches!(merged, Variable::Object(_) | Variable::Array(_)) {
            return None;
        }
        for p in rest {
            let value = self.value(walk, *p)?;
            match &value {
                Variable::Object(_) if !super::rows::merge_exact(&merged, &value) => return None,
                Variable::Object(_) | Variable::Array(_) => {}
                _ => return None,
            }
            merged = merged.join_value(&value);
        }
        Some(merged)
    }

    fn input_value(&self, walk: &mut Walk, event: &BatchEvent<'a>, parents: &[Slot]) -> Variable {
        if !event.input {
            return Variable::Null;
        }
        if let Some(merged) = self.input_of(walk, event.slot) {
            return merged;
        }
        let values: SmallVec<[Variable; 4]> = parents
            .iter()
            .filter_map(|p| self.value(walk, *p))
            .collect();
        crate::compiled::merge::merge_values(values.iter())
    }

    fn decoded(&self, walk: &mut Walk, slots: &[Slot]) -> Option<Variable> {
        let mut merged: Option<Variable> = None;
        for slot in slots {
            let value = self.value(walk, *slot)?;
            merged = Some(match merged {
                None => value,
                Some(cur) => super::native::deep_merge(&cur, &value),
            });
        }
        merged
    }

    fn sourced(&self, walk: &mut Walk, parents: &[Slot]) -> SmallVec<[(Slot, Variable); 4]> {
        parents
            .iter()
            .filter_map(|p| self.value(walk, *p).map(|value| (*p, value)))
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_row(
        &self,
        row: usize,
        request: &Asked,
        owned: Option<&Variable>,
        header: &str,
        seed: Option<u64>,
        failure: Option<(&str, &str)>,
        out: &mut String,
    ) {
        let plan = self.plan();
        let rows = self.rows();
        let mut writer = RowWriter::new(&self.template);
        let mut walk = plan.walk.borrow_mut();
        walk.reset(self.slots);
        writer.begin(header, seed, out);
        let begun = out.len();
        let mut key = plan.keys.borrow_mut();
        let mut reuse = plan.reuse.borrow_mut();
        let mut codable =
            failure.is_none() && rows > 1 && !reuse.off && self.row_key(plan, row, &mut reuse.key);
        if codable {
            if let Some(text) = reuse.texts.get(&reuse.key) {
                out.push_str(text);
                reuse.hits += 1;
                return;
            }
        }
        if !reuse.off && rows > 1 {
            reuse.misses += 1;
            if reuse.misses >= 64 && reuse.hits * 2 < reuse.misses || reuse.texts.len() >= 4096 {
                reuse.off = true;
                reuse.texts = Default::default();
                codable = false;
            }
        }
        drop(reuse);
        let index = self.index();
        let last = failure.and_then(|_| index.row(row).next_back().map(|(at, _)| at));
        for (at, position) in index.row(row) {
            let event = &self.events[at];
            let node = self.template.node(event.slot);
            let structural = node.is_some_and(|n| n.structural);
            let failed = last == Some(at) && matches!(event.output, Some(Value::Null));
            let row_fact = match &event.facts {
                Facts::Rows(facts) => facts.get(position),
                _ => None,
            };
            let built;
            let head: &str = match failed || node.is_some_and(|n| n.bare.is_some()) {
                false => {
                    let end = plan.caches.get(at + 1).map(|next| next.head);
                    &plan.heads[plan.caches[at].head..end.unwrap_or(plan.heads.len())]
                }
                true => {
                    let error = failure
                        .filter(|(id, _)| node.is_some_and(|n| *id == &*n.id))
                        .map(|(_, message)| message);
                    let fact = row_fact.unwrap_or(&Fact::None);
                    built =
                        writer.head_of(event.slot, fact, Some(event.ns), failed.then_some(error));
                    &built
                }
            };
            let parents = walk.parents(event);
            codable &= !failed && node.is_some_and(|n| n.bare.is_none()) && parents.len() < 2;
            let mut shown: SmallVec<[Slot; 4]> = SmallVec::new();
            let mut explicit = false;
            let joined = match (writer.first(), parents.len(), event.input) {
                (false, 2.., true) => self.joins(&mut walk, &parents),
                _ => None,
            };
            let commutes = joined.is_some();
            let merged = match (joined, writer.first(), parents.len(), event.input) {
                (Some(Joined::Ready(value)), ..) => Some(Some(value)),
                (Some(Joined::Deferred), ..) => Some(None),
                (Some(Joined::Explicit), ..) => None,
                (None, false, 2.., true) => self.merged(&mut walk, &parents).map(Some),
                _ => None,
            };
            match (writer.first(), parents.as_slice(), event.input) {
                (true, [], false) => {}
                (false, [p], true)
                    if walk
                        .ran(*p)
                        .is_some_and(|(pe, pp)| self.events[pe].container(pp)) => {}
                (false, [_, _, ..], true) if merged.is_some() => {
                    let open: SmallVec<[Slot; 4]> = writer.open().iter().copied().collect();
                    let reordered = open.len() == parents.len()
                        && open != parents
                        && parents.iter().all(|parent| open.contains(parent));
                    if reordered
                        && (commutes
                            || merged
                                .as_ref()
                                .and_then(Option::as_ref)
                                .is_some_and(|merged| {
                                    self.merged(&mut walk, &open)
                                        .is_some_and(|other| super::native::veq(&other, merged))
                                }))
                    {
                        shown = open;
                    }
                    match merged {
                        Some(Some(merged)) => walk.set_input(event.slot, merged),
                        Some(None) => walk.set_pending(event.slot, parents.clone()),
                        None => {}
                    }
                }
                _ => explicit = true,
            }
            codable &= !explicit;
            if explicit {
                let input =
                    event.input_projection(position, self.input_value(&mut walk, event, &parents));
                let open: SmallVec<[Slot; 8]> = writer.open().iter().copied().collect();
                let open = self.decoded(&mut walk, &open);
                let merged = self.decoded(&mut walk, &parents);
                let sources = self.sourced(&mut walk, &parents);
                writer.sources(request.get(), sources.into_iter());
                writer.input(
                    head,
                    &input,
                    open.as_ref(),
                    &parents,
                    merged.as_ref(),
                    request.get(),
                    out,
                );
                walk.set_input(event.slot, input);
            } else {
                let shown = match shown.is_empty() {
                    true => &parents,
                    false => &shown,
                };
                let open: SmallVec<[Slot; 8]> = writer.open().iter().copied().collect();
                let input = match (
                    writer.first() || open.as_slice() == shown.as_slice(),
                    shown.as_slice(),
                ) {
                    (true, _) | (false, []) => None,
                    (false, [p]) => self.value(&mut walk, *p),
                    (false, _) => self.input_of(&mut walk, event.slot),
                };
                codable &= input.is_none();
                match input {
                    None => {
                        writer.node(head, shown, out);
                    }
                    Some(input) if self.adds_key(&walk, &open, &input) => {
                        writer.merged_input(head, &input, shown, out);
                    }
                    Some(input) => {
                        let parts: SmallVec<[Variable; 8]> = open
                            .iter()
                            .filter_map(|slot| self.value(&mut walk, *slot))
                            .collect();
                        let parts: SmallVec<[&Variable; 8]> = parts.iter().collect();
                        match parts.len() == open.len() && super::native::merges_to(&parts, &input)
                        {
                            true => writer.node(head, &open, out),
                            false => writer.merged_input(head, &input, shown, out),
                        };
                    }
                }
            }
            if let Some(place) = walk.place_mut(event.slot) {
                place.ran = Some((at as u32, position as u32));
            }
            let generic = explicit
                || !structural
                || matches!(
                    row_fact,
                    Some(Fact::Data(_) | Fact::Sub { .. } | Fact::Items(_) | Fact::Branches(_))
                );
            let parent = parents.first().copied();
            let start = out.len();
            let merged = walk.merged(event.slot);
            let columnar = match (generic, parent, merged) {
                (false, Some(_), false) => self.keyer(plan, at).and_then(|keyer| {
                    self.fact(at, position)
                        .filter(|fact| *fact < keyer.facts)
                        .map(|fact| (keyer, keyer.key(fact, position)))
                }),
                _ => None,
            };
            let mut pending = None;
            if let Some((keyer, code)) = columnar {
                let mut bodied = keyer.bodies.borrow_mut();
                let mut spare = Body::Rowwise;
                let body = match &mut *bodied {
                    Bodied::Dense(bodies) => &mut bodies[code as usize],
                    Bodied::Sparse(bodies) if bodies.len() >= 1 << 16 => {
                        bodies.get_mut(&code).unwrap_or(&mut spare)
                    }
                    Bodied::Sparse(bodies) => bodies.entry(code).or_insert(Body::Unknown),
                };
                match body {
                    Body::Text(text) => {
                        out.push_str(text);
                        drop(bodied);
                        writer.end(event.slot, out);
                        continue;
                    }
                    Body::Template(parts) => {
                        let Facts::Results((_, cols)) = &event.facts else {
                            unreachable!()
                        };
                        out.push_str(&parts[0]);
                        for (hole, part) in keyer.holes.iter().zip(&parts[1..]) {
                            writer.put(&cols.get(*hole, position), out);
                            out.push_str(part);
                        }
                        drop(bodied);
                        writer.end(event.slot, out);
                        codable = false;
                        continue;
                    }
                    Body::Rowwise => {}
                    Body::Unknown => {
                        match self.exact(plan, at, position, &walk, &mut key, &keyer.holes) {
                            true => pending = Some((keyer, code)),
                            false => *body = Body::Rowwise,
                        }
                    }
                }
            }
            let encoded = match generic {
                true => Err("generic"),
                false => self.structural(
                    plan,
                    at,
                    position,
                    parent,
                    &parents,
                    &mut walk,
                    request,
                    owned,
                    &mut writer,
                    start,
                    out,
                ),
            };
            let varied = writer.varied();
            codable &= !generic
                && !varied
                && encoded.is_ok()
                && (pending.is_some() || self.constant(event));
            if encoded.is_err() {
                out.truncate(start);
                writer.retry();
                let input = self.input_value(&mut walk, event, &parents);
                let output = self.value(&mut walk, event.slot).unwrap_or(Variable::Null);
                let fact = match row_fact {
                    Some(fact) => fact.clone(),
                    None => event.facts.at(position),
                };
                let sources = self.sourced(&mut walk, &parents);
                writer.sources(request.get(), sources.into_iter());
                writer.record(
                    &super::rows::Shown {
                        slot: event.slot,
                        input: &input,
                        output: &output,
                        fact: &fact,
                        request: request.get(),
                        failed,
                    },
                    out,
                );
                pending = None;
            }
            if varied {
                if let Some((keyer, code)) = pending.take() {
                    match &mut *keyer.bodies.borrow_mut() {
                        Bodied::Dense(bodies) => bodies[code as usize] = Body::Rowwise,
                        Bodied::Sparse(bodies) => {
                            bodies.insert(code, Body::Rowwise);
                        }
                    }
                }
            }
            if let Some((keyer, code)) = pending {
                let text = match keyer.holes.is_empty() {
                    true => Body::Text(out[start..].into()),
                    false => {
                        codable = false;
                        self.template(at, &keyer.holes, &writer, position, start, out)
                    }
                };
                match &mut *keyer.bodies.borrow_mut() {
                    Bodied::Dense(bodies) => bodies[code as usize] = text,
                    Bodied::Sparse(bodies) => {
                        bodies.insert(code, text);
                    }
                }
            }
            writer.end(event.slot, out);
        }
        writer.finish(out);
        if codable {
            let mut reuse = plan.reuse.borrow_mut();
            if !reuse.off {
                let text = out[begun..].into();
                let key = reuse.key.clone();
                reuse.texts.insert(key, text);
            }
        }
    }

    fn constant(&self, event: &BatchEvent<'a>) -> bool {
        match &event.encoding {
            Encoding::Null | Encoding::Passed => true,
            Encoding::Request => self.derived,
            _ => false,
        }
    }

    fn row_key(&self, plan: &Plan<'a>, row: usize, out: &mut Vec<u64>) -> bool {
        out.clear();
        let mut ran: SmallVec<[(u32, u32); 16]> = SmallVec::from_elem((ABSENT, 0), self.slots);
        let mut first = true;
        let index = self.index();
        for (at, position) in index.row(row) {
            let event = &self.events[at];
            if matches!(index, RowIndex::Selected { .. }) {
                out.push(at as u64);
            }
            if self
                .template
                .node(event.slot)
                .is_none_or(|node| !node.structural || node.bare.is_some())
            {
                return false;
            }
            let mut parents = event.parents.iter().filter(|parent| {
                ran.get(**parent as usize)
                    .is_some_and(|(at, _)| *at != ABSENT)
            });
            let parent = parents.next().copied();
            if parents.next().is_some() {
                return false;
            }
            match (first, parent, event.input) {
                (true, None, false) => {}
                (false, Some(parent), true) => {
                    let (at, position) = ran[parent as usize];
                    if !self.events[at as usize].container(position as usize) {
                        return false;
                    }
                }
                _ => return false,
            }
            let columnar = parent.and_then(|_| self.keyer(plan, at)).and_then(|keyer| {
                self.fact(at, position)
                    .filter(|fact| *fact < keyer.facts)
                    .map(|fact| (keyer, keyer.key(fact, position)))
            });
            match columnar {
                Some((keyer, code)) => {
                    if !keyer.holes.is_empty() {
                        return false;
                    }
                    let rowwise = match &*keyer.bodies.borrow() {
                        Bodied::Dense(bodies) => matches!(bodies[code as usize], Body::Rowwise),
                        Bodied::Sparse(bodies) => match bodies.get(&code) {
                            Some(body) => matches!(body, Body::Rowwise),
                            None => bodies.len() >= 1 << 16,
                        },
                    };
                    if rowwise {
                        return false;
                    }
                    out.extend_from_slice(&[1, code]);
                }
                None => {
                    if !self.constant(event) || !Self::fact_key(&event.facts, position, out) {
                        return false;
                    }
                }
            }
            if let Some(place) = ran.get_mut(event.slot as usize) {
                *place = (at as u32, position as u32);
            }
            first = false;
        }
        true
    }

    fn fact_key(facts: &Facts<'a>, position: usize, out: &mut Vec<u64>) -> bool {
        let list = |out: &mut Vec<u64>, items: &[u32]| {
            out.push(items.len() as u64);
            out.extend(items.iter().map(|item| u64::from(*item)));
        };
        match facts {
            Facts::None => out.push(3),
            Facts::First(rules) => {
                out.push(4);
                out.push(
                    rules
                        .get(position)
                        .copied()
                        .flatten()
                        .map_or(0, |rule| u64::from(rule) + 1),
                );
            }
            Facts::Branches(taken) => {
                let Some(taken) = taken.get(position) else {
                    return false;
                };
                out.push(5);
                list(out, taken);
            }
            Facts::Collected(rules) => match rules.get(position) {
                Some(rules) => {
                    out.push(6);
                    list(out, rules);
                }
                None => out.push(7),
            },
            Facts::Rows(facts) => match facts.get(position) {
                Some(Fact::None) => out.push(8),
                Some(Fact::Hit(rule)) => out.extend_from_slice(&[9, u64::from(*rule)]),
                Some(Fact::Hits(rules)) => {
                    out.push(10);
                    list(out, rules);
                }
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn structural(
        &self,
        plan: &Plan<'a>,
        at: usize,
        position: usize,
        parent: Option<Slot>,
        parents: &[Slot],
        walk: &mut Walk,
        request: &Asked,
        owned: Option<&Variable>,
        writer: &mut RowWriter<'_>,
        start: usize,
        out: &mut String,
    ) -> Result<(), &'static str> {
        writer.request_only();
        let encoded = self.encode(
            plan, at, position, parent, walk, request, owned, writer, out,
        );
        if !writer.missed() {
            return encoded;
        }
        let (hit, miss) = plan.caches[at].narrow.get();
        if miss <= hit {
            out.truncate(start);
            writer.retry();
            writer.sources(request.get(), std::iter::empty());
            super::rows::unresolved(true);
            let narrow = self.encode(
                plan, at, position, parent, walk, request, owned, writer, out,
            );
            let resolved = !super::rows::unresolved(true);
            plan.caches[at].narrow.set(match resolved {
                true => (hit.saturating_add(1), miss),
                false => (hit, miss.saturating_add(1)),
            });
            if resolved {
                return narrow;
            }
        }
        out.truncate(start);
        writer.retry();
        let sources = self.sourced(walk, parents);
        writer.sources(request.get(), sources.into_iter());
        self.encode(
            plan, at, position, parent, walk, request, owned, writer, out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn encode(
        &self,
        plan: &Plan<'a>,
        at: usize,
        position: usize,
        parent: Option<Slot>,
        walk: &mut Walk,
        request: &Asked,
        owned: Option<&Variable>,
        writer: &mut RowWriter<'_>,
        out: &mut String,
    ) -> Result<(), &'static str> {
        let event = &self.events[at];
        let slot = event.slot;
        let span = match &event.facts {
            Facts::Loop(spans, _) => spans.get(position).copied(),
            _ => None,
        };
        let results = match (&event.facts, span) {
            (Facts::Results(_), _) => true,
            (Facts::Loop(_, inner), Some((_, count))) => {
                count > 0 && matches!(inner.as_ref(), Facts::Results(_))
            }
            (Facts::Rows(facts), _) => matches!(facts.get(position), Some(Fact::Results(_))),
            _ => false,
        };
        let rowed: Option<Vec<(&str, Variable)>> = match &event.facts {
            Facts::Rows(facts) => match facts.get(position) {
                Some(Fact::Results(found)) => {
                    let mut sorted: Vec<(&str, Variable)> = found
                        .iter()
                        .map(|(key, value)| (&**key, value.clone()))
                        .collect();
                    sorted.sort_by(|a, b| a.0.cmp(b.0));
                    if sorted.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                        return Err("results keys");
                    }
                    let nested = |a: &str, b: &str| {
                        b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'.'
                    };
                    let tangled = sorted.iter().any(|(key, _)| {
                        key.split('.').any(|part| part.starts_with('$'))
                            || sorted.iter().any(|(other, _)| nested(key, other))
                    });
                    let reserved = self
                        .template
                        .node(slot)
                        .and_then(|node| node.at.as_deref())
                        .is_some_and(|path| path.split('.').any(|part| part.starts_with('$')));
                    if tangled || reserved {
                        return Err("row fact: results");
                    }
                    Some(sorted)
                }
                _ => None,
            },
            _ => None,
        };
        let packed = match span {
            Some((start, count)) => self.packed(at, start, count),
            None => None,
        };
        let around = walk.parents(event);
        let mut listed: SmallVec<[Option<(String, bool)>; 8]> = SmallVec::new();
        let fetched: SmallVec<[Variable; 8]> = match &event.facts {
            Facts::Results((_, leaves)) => (0..leaves.len())
                .map(|index| {
                    let direct = match &event.encoding {
                        Encoding::Checked(_) => None,
                        _ => leaves
                            .listed(index, position)
                            .and_then(|(leaf, row)| self.listed(walk, &around, leaf, row)),
                    };
                    let value = match direct {
                        Some(_) => Variable::Bool(true),
                        None => leaves.get(index, position),
                    };
                    listed.push(direct);
                    value
                })
                .collect(),
            _ => SmallVec::new(),
        };
        let listed_free = listed.iter().flatten().all(|(_, free)| *free);
        let itemized = span.is_none()
            || self
                .template
                .node(slot)
                .is_some_and(|node| node.items.is_some());
        // A loop without result facts must supply its own output. If the
        // entire output is one list, the column writer can emit it directly.
        let write_loop = |walk: &Walk, out: &mut String| {
            let Some(Value::Data(after)) = &event.output else {
                return None;
            };
            let (key, leaf) = after.single_field(position)?;
            let (text, _) = self.listed(walk, &around, leaf, position)?;
            out.push_str(",\"output\":{");
            super::value::write_str(key, out);
            out.push(':');
            out.push_str(&text);
            out.push('}');
            Some(())
        };
        let mut items = false;
        match &event.encoding {
            Encoding::Null | Encoding::Passed => {}
            Encoding::Request if self.derived => {}
            Encoding::Request => {
                let Some(value) = self.value(walk, slot) else {
                    return Err("request");
                };
                let same = match (&value, owned) {
                    (Variable::Object(a), Some(Variable::Object(b))) => Rc::ptr_eq(a, b),
                    (Variable::Array(a), Some(Variable::Array(b))) => Rc::ptr_eq(a, b),
                    _ => false,
                };
                if !same && !super::native::veq(&value, request.get()) {
                    return Err("request changed");
                }
            }
            Encoding::Results(complete) => {
                if complete
                    .as_ref()
                    .is_some_and(|complete| !complete[position])
                {
                    return Err("generic");
                }
            }
            Encoding::Checked(false)
                if !results && span.is_some() && write_loop(walk, out).is_some() => {}
            Encoding::Checked(pass) => {
                let after = self.value(walk, slot).ok_or("checked output")?;
                let before = match pass {
                    false => None,
                    true => {
                        let before = match self.input_of(walk, slot) {
                            Some(merged) => Some(merged),
                            None => parent.and_then(|p| self.value(walk, p)),
                        };
                        Some(before.ok_or("checked input")?)
                    }
                };
                let entries = match (results, &rowed) {
                    (true, Some(rowed)) => vec![rowed.clone()],
                    (true, None) => self.entries(at, position),
                    (false, _) => Vec::new(),
                };
                let fits = results
                    && writer
                        .expected(slot, before.as_ref(), &entries, span.is_some())
                        .is_some_and(|expected| super::native::veq(&expected, &after));
                match (before, fits, span) {
                    (None, true, _) => {}
                    (None, false, _) => {
                        if !writer.output(&after, out) {
                            return Err("value");
                        }
                    }
                    (Some(_), true, None) => writer.output_from("input+results", out),
                    (Some(_), true, Some(_)) if itemized => {
                        writer.output_from("input+items+results", out);
                        items = true;
                    }
                    (Some(before), _, _) => {
                        let (Variable::Object(a), Variable::Object(b)) = (&before, &after) else {
                            return Err("checked shape");
                        };
                        let (a, b) = (a.borrow(), b.borrow());
                        for (key, value) in b.iter() {
                            writer.touched(key, a.get(key), Some(value));
                        }
                        for (key, value) in a.iter() {
                            if !b.contains_key(key) {
                                writer.touched(key, Some(value), None);
                            }
                        }
                        if !writer.edits(results.then_some("input"), out) {
                            return Err("value");
                        }
                    }
                }
            }
            Encoding::Patch | Encoding::Touched(_) => {
                let free = match (&rowed, &packed) {
                    (Some(rowed), _) => {
                        rowed.iter().all(|(_, value)| super::rows::null_free(value))
                    }
                    (None, Some(nulls)) => !nulls,
                    (None, None) => listed_free && self.null_free(at, position, &fetched, walk),
                };
                match (results, free, span) {
                    (true, true, None) => writer.output_from("input+results", out),
                    (true, true, Some(_)) if itemized => {
                        writer.output_from("input+items+results", out);
                        items = true;
                    }
                    _ => {
                        let (Some(keys), Some(parent)) = (self.template.touched(slot), parent)
                        else {
                            return Err("touched");
                        };
                        let mut unsettled: SmallVec<[Arc<str>; 4]> = SmallVec::new();
                        let edited = match self.edited(plan, at) {
                            Some((input, after, edits)) if !walk.merged(slot) => {
                                let texts: std::cell::RefCell<Vec<(String, String)>> =
                                    Default::default();
                                let edited = after.edit(
                                    input,
                                    edits,
                                    position,
                                    &mut *writer,
                                    &mut |pointer, leaf, row| match self
                                        .listed(walk, &around, leaf, row)
                                    {
                                        Some((text, _)) => {
                                            texts.borrow_mut().push((pointer.to_string(), text));
                                            true
                                        }
                                        None => false,
                                    },
                                    &mut |top| unsettled.push(top.clone()),
                                );
                                for (pointer, text) in texts.into_inner() {
                                    writer.set_text(&pointer, text);
                                }
                                edited
                            }
                            _ => None,
                        };
                        if edited != Some(false) {
                            writer.vary();
                        }
                        let rest: &[Arc<str>] = match edited {
                            Some(_) => &unsettled,
                            None => keys,
                        };
                        let fielded = plan.caches[at].fielded;
                        for key in rest.iter().filter(|_| fielded) {
                            let Some(after) = self.field(walk, slot, key) else {
                                return Err("touched input");
                            };
                            let before = match &after {
                                Some(_) => self.input_key(walk, slot, Some(parent), key),
                                None => self
                                    .input_exists(walk, slot, Some(parent), key)
                                    .map(|exists| exists.then_some(Variable::Null)),
                            };
                            let Some(before) = before else {
                                return Err("touched input");
                            };
                            writer.touched(key, before.as_ref(), after.as_ref());
                        }
                        if !fielded && !rest.is_empty() {
                            let before = match self.input_of(walk, slot) {
                                Some(merged) => Some(merged),
                                None => self.value(walk, parent),
                            };
                            let (Some(before), Some(after)) = (before, self.value(walk, slot))
                            else {
                                return Err("touched input");
                            };
                            let (Variable::Object(a), Variable::Object(b)) = (&before, &after)
                            else {
                                return Err("touched shape");
                            };
                            let (a, b) = (a.borrow(), b.borrow());
                            for key in rest {
                                writer.touched(key, a.get_str(key), b.get_str(key));
                            }
                        }
                        if !writer.edits(results.then_some("input"), out) {
                            return Err("value");
                        }
                    }
                }
            }
        }
        let ok = match &event.facts {
            Facts::None => true,
            Facts::Results((keys, _)) => {
                let Some(sorted) = &keys.sorted else {
                    return Err("results keys");
                };
                writer.results_with(
                    slot,
                    sorted.iter().map(|(i, label)| {
                        (
                            &**label,
                            &fetched[*i as usize],
                            listed[*i as usize].as_ref().map(|(text, _)| text.as_str()),
                        )
                    }),
                    out,
                )
            }
            Facts::Loop(_, inner) => {
                let Some((start, count)) = span else {
                    return Err("loop span");
                };
                let range = start as usize..(start + count) as usize;
                match inner.as_ref() {
                    Facts::Results((keys, leaves)) if count > 0 => {
                        let Some(sorted) = &keys.sorted else {
                            return Err("results keys");
                        };
                        let keys = &keys.keys;
                        let aligned = count >= 2 && !keys.is_empty();
                        let ok = match keys.iter().any(|k| k.starts_with('$')) {
                            _ if aligned => writer.result_columns(
                                slot,
                                sorted.iter().map(|(k, label)| {
                                    (
                                        &**label,
                                        range
                                            .clone()
                                            .map(|item| leaves.get(*k as usize, item))
                                            .collect(),
                                    )
                                }),
                                out,
                            ),
                            true => {
                                writer.results_open(out);
                                let mut ok = true;
                                for (i, item) in range.enumerate() {
                                    ok &= writer.result_item(
                                        i == 0,
                                        sorted.iter().map(|(k, _)| {
                                            (&*keys[*k as usize], leaves.get(*k as usize, item))
                                        }),
                                        out,
                                    );
                                }
                                writer.results_close(slot, out);
                                ok
                            }
                            false => {
                                let list: Vec<Variable> = range
                                    .map(|item| {
                                        let mut map =
                                            zen_types::variable::VariableMap::with_capacity(
                                                sorted.len(),
                                            );
                                        for (k, _) in sorted.iter() {
                                            map.insert(
                                                (&*keys[*k as usize]).into(),
                                                leaves.get(*k as usize, item),
                                            );
                                        }
                                        Variable::from_object(map)
                                    })
                                    .collect();
                                writer.results_list(slot, &list, out)
                            }
                        };
                        ok && (!items || writer.items(slot, out))
                    }
                    Facts::First(rules) => {
                        writer.items(slot, out);
                        writer.rows_per_item(
                            slot,
                            rules[range.clone()]
                                .iter()
                                .map(|rule| Some(rule.as_slice())),
                            out,
                        )
                    }
                    Facts::Collected(rules) => {
                        writer.items(slot, out);
                        writer.rows_per_item(
                            slot,
                            rules[range.clone()]
                                .iter()
                                .map(|rules| Some(rules.as_slice())),
                            out,
                        )
                    }
                    Facts::Results(_) => {
                        writer.empty_loop(out);
                        true
                    }
                    _ => false,
                }
            }
            Facts::First(rules) => match rules.get(position).copied().flatten() {
                Some(rule) => writer.rows(slot, &[rule], out),
                None => true,
            },
            Facts::Branches(taken) => match taken.get(position) {
                Some(taken) => writer.branches(slot, taken, out),
                None => false,
            },
            Facts::Collected(rules) => match rules.get(position) {
                Some(rules) => writer.rows(slot, rules, out),
                None => true,
            },
            Facts::Rows(facts) => match facts.get(position) {
                Some(Fact::None) => true,
                Some(Fact::Hit(rule)) => writer.rows(slot, &[*rule], out),
                Some(Fact::Hits(rules)) => writer.rows(slot, rules, out),
                Some(Fact::Results(_)) => match rowed {
                    Some(rowed) => writer.results(slot, rowed.into_iter(), out),
                    None => return Err("row fact: results"),
                },
                Some(Fact::Items(_)) => return Err("row fact: items"),
                Some(Fact::Data(_)) => return Err("row fact: data"),
                Some(Fact::Sub { .. }) => return Err("row fact: sub"),
                Some(Fact::Branches(_)) => return Err("row fact: branches"),
                None => false,
            },
        };
        match ok {
            true => Ok(()),
            false => Err("fact"),
        }
    }

    fn entries(&self, at: usize, position: usize) -> Vec<Vec<(&str, Variable)>> {
        fn item<'k>(keys: &'k ResultKeys, leaves: &Cols, item: usize) -> Vec<(&'k str, Variable)> {
            let sorted = keys.sorted.iter().flat_map(|sorted| sorted.iter());
            sorted
                .map(|(k, _)| (&*keys.keys[*k as usize], leaves.get(*k as usize, item)))
                .collect()
        }
        match &self.events[at].facts {
            Facts::Results((keys, leaves)) if keys.sorted.is_some() => {
                vec![item(keys, leaves, position)]
            }
            Facts::Loop(spans, inner) => match (spans.get(position), inner.as_ref()) {
                (Some(&(start, count)), Facts::Results((keys, leaves)))
                    if keys.sorted.is_some() =>
                {
                    (start..start + count)
                        .map(|at| item(keys, leaves, at as usize))
                        .collect()
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn null_free(&self, at: usize, position: usize, fetched: &[Variable], walk: &mut Walk) -> bool {
        match &self.events[at].facts {
            Facts::Results((keys, _)) if keys.sorted.is_some() => fetched.iter().all(|value| {
                let address = match value {
                    Variable::Array(items) => Rc::as_ptr(items) as usize,
                    Variable::Object(map) => Rc::as_ptr(map) as usize,
                    _ => return super::rows::null_free(value),
                };
                if let Some((_, free)) = walk.free.iter().find(|(known, _)| *known == address) {
                    return *free;
                }
                let free = super::rows::null_free(value);
                walk.free.push((address, free));
                free
            }),
            Facts::Loop(spans, inner) => {
                let (Some(&(start, count)), Facts::Results((keys, leaves))) =
                    (spans.get(position), inner.as_ref())
                else {
                    return false;
                };
                keys.sorted.is_some()
                    && (start..start + count).all(|item| {
                        (0..leaves.len())
                            .all(|index| super::rows::null_free(&leaves.get(index, item as usize)))
                    })
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::union;
    use serde_json::json;
    use zen_expression::Variable;

    #[test]
    fn row_index_keeps_path_order_and_local_positions() {
        use super::{BatchEvent, Encoding, Facts, RowIndex};
        let event = |rows: &[usize]| BatchEvent {
            slot: 0,
            parents: Default::default(),
            rows: rows.into(),
            input: false,
            joined_input: None,
            output: None,
            ns: 0,
            facts: Facts::None,
            encoding: Encoding::Passed,
        };
        let all = RowIndex::new(3, &[event(&[0, 1, 2]), event(&[0, 1, 2])]);
        assert!(matches!(all, RowIndex::All(_)));
        assert_eq!(all.row(2).collect::<Vec<_>>(), [(0, 2), (1, 2)]);
        let index = RowIndex::new(4, &[event(&[0, 2]), event(&[1]), event(&[2, 1, 0])]);
        assert_eq!(index.row(0).collect::<Vec<_>>(), [(0, 0), (2, 2)]);
        assert_eq!(index.row(1).collect::<Vec<_>>(), [(1, 0), (2, 1)]);
        assert_eq!(index.row(2).next_back(), Some((2, 0)));
        assert_eq!(index.row(3).len(), 0);
    }

    #[test]
    fn trace_union_only_accepts_order_independent_writes() {
        let a = Variable::from(json!({"nested":{"x":1}, "kept":{"null":null}}));
        let b = Variable::from(json!({"nested":{"y":2}}));
        let c = Variable::from(json!({"nested":{"z":3}}));
        let expected = json!({"nested":{"x":1,"y":2,"z":3}, "kept":{"null":null}});
        assert_eq!(
            union(&[a.clone(), b.clone(), c.clone()])
                .unwrap()
                .to_value(),
            expected
        );
        assert_eq!(union(&[c, b, a.clone()]).unwrap().to_value(), expected);
        for conflict in [
            json!({"q":null}),
            json!({"nested":{"y":null}}),
            json!({"nested":{"x":2}}),
            json!({"nested":[]}),
        ] {
            let other = Variable::from(conflict);
            assert!(union(&[a.clone(), other.clone()]).is_none());
            assert!(union(&[other, a.clone()]).is_none());
        }
    }
}
