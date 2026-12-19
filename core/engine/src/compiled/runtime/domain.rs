//! A map owns the mapping from each compact child row to the row and local
//! index in its immediate caller. Applying this same mapping at each call
//! depth composes selection, zero-length lists, faults and observation.
use super::bindings::Projection;
use super::data::masked;
use super::{Data, Key};
use crate::compiled::census::Census;
use crate::compiled::core::list::{Layout, Offsets, Positions};
use crate::compiled::leaf::{Bits, ColumnBuilder, Leaf, List, Records, Store};
use crate::compiled::shred::Members;
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(crate) struct Domain<'a> {
    pub items: Data<'a>,
    pub(super) offsets: Rc<Offsets>,
    valid: Vec<u64>,
    singles: Vec<u64>,
    // Missing and explicit null singleton receivers have no child. An empty
    // array also has no child, but is valid and must produce an empty array.
    present: Option<Vec<u64>>,
    // An optional receiver of another type is untouched by a named map.
    untouched: Option<Leaf<'a>>,
    staged: Cell<bool>,
    pending: RefCell<Vec<Deferred>>,
}

// A scope can wrap an actual mutable item to inject a parent. A reference
// to that parent reaches the real receiver without necessarily reaching
// the wrapper. Keep that distinction through row selection.
#[derive(Clone, Debug)]
pub(super) struct Tracking {
    name: Key,
    targets: Rc<[Variable]>,
    saved: Rc<RefCell<Vec<Deferred>>>,
}

#[derive(Debug)]
struct Deferred {
    receiver: Variable,
    field: Key,
    value: Option<Variable>,
}

impl Deferred {
    fn swap(mut self) -> Self {
        if let Variable::Object(object) = &self.receiver {
            let mut object = object.borrow_mut();
            self.value = match self.value {
                Some(value) => object.insert_str(&self.field, value),
                None => object.remove_str(&self.field),
            };
        }
        self
    }
}

impl Tracking {
    pub(super) fn pick(&self, rows: &[usize]) -> Self {
        Self {
            name: self.name.clone(),
            targets: rows.iter().map(|&row| self.targets[row].clone()).collect(),
            saved: self.saved.clone(),
        }
    }

    pub(super) fn prepare(&self, row: usize, key: &str, value: &Variable) -> bool {
        if !matches!(value, Variable::Object(_) | Variable::Array(_)) {
            return false;
        }
        let Some(path) = DotPath::tail(key, &self.name) else {
            return false;
        };
        let original = &self.targets[row];
        let Variable::Object(target) = original else {
            return false;
        };
        if !value.reaches_any(&[Rc::as_ptr(target).cast()]) {
            return false;
        }
        // Remember the leaf or the first ancestor that will be created.
        let mut receiver = original.clone();
        let mut fields = path.split('.').peekable();
        while let Some(field) = fields.next() {
            let Variable::Object(object) = &receiver else {
                break;
            };
            let prior = object.borrow().get_str(field).cloned();
            match prior {
                Some(next) if fields.peek().is_some() => receiver = next,
                value => {
                    self.saved.borrow_mut().push(Deferred {
                        receiver,
                        field: Key::from(field),
                        value,
                    });
                    break;
                }
            }
        }
        true
    }
}

// Distinguish the physical arrays behind a stitched/masked projection
// without asking a list for its Variable. Dynamic cells already hold handles.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Source {
    Native(*const (), bool),
    Objects,
    Other,
}

impl<'a> Domain<'a> {
    fn native(column: Column<'a>, projection: Option<&Projection>) -> Option<Data<'a>> {
        let child = column.items()?.resolved();
        let children = match child.values {
            Values::Struct { fields, len } => {
                let alive = child.validity.map(|(bits, at)| Bits::window(bits, at, len));
                let fields = fields
                    .iter()
                    .filter(|(key, _)| projection.is_none_or(|p| p.includes(&DotPath::escape(key))))
                    .map(|(key, field)| {
                        let leaf = Leaf::input(*field, len);
                        let leaf = match &alive {
                            Some(bits) => masked(leaf, bits.clone()),
                            None => leaf,
                        };
                        (Key::from(DotPath::escape(key).as_ref()), leaf)
                    })
                    .collect();
                let mut data = Data::from_fields(len, fields);
                data.nulls = alive.and_then(|bits| {
                    (!Bits::full(&bits, 0, len))
                        .then(|| Bits::of(len, |row| !Bits::get(&bits, row)).into())
                });
                data
            }
            _ => Data::one(Key::from(""), Leaf::input(child, child.len())),
        };
        Some(children)
    }

    fn packed(records: &Records<'a>, projection: Option<&Projection>) -> Data<'a> {
        let count = records.count();
        let keep = |path: &str| projection.is_none_or(|p| p.includes(path));
        let fields = records
            .fields()
            .iter()
            .filter(|(path, _, _)| keep(path.as_str()))
            .map(|(path, leaf, mask)| {
                let value = if Bits::full(mask, 0, count) {
                    leaf.clone()
                } else {
                    Leaf::masked(leaf.clone(), mask)
                };
                (Key::from(path.as_str()), value)
            })
            .collect();
        let mut children = Data::from_fields(count, fields);
        if !std::ptr::eq(records.fields(), records.ordered_fields()) {
            children.order = Some(
                records
                    .ordered_fields()
                    .iter()
                    .filter(|(path, _, _)| keep(path.as_str()))
                    .map(|(path, _, mask)| (Key::from(path.as_str()), mask.clone()))
                    .collect(),
            );
        }
        children.nulls = records.nulls();
        children
    }

    fn source(leaf: &Leaf<'a>) -> bool {
        match leaf {
            Leaf::Input(input) => input.column.resolved().items().is_some(),
            Leaf::Typed(array) => matches!(array.store(), Store::List { .. }),
            Leaf::Records(_) | Leaf::List(_) => true,
            _ => false,
        }
    }

    // Resolve the actual source behind a join. Picking or masking a list
    // never requires gathering the unselected children.
    fn origin<'s>(leaf: &'s Leaf<'a>, row: usize) -> Option<(&'s Leaf<'a>, usize)> {
        let (source, at) = leaf.origin(row)?;
        match source {
            Leaf::Dated(dated) => Self::origin(dated.dense(), at),
            _ => Some((source, at)),
        }
    }

    fn plain(item: &Variable, named: bool, last: &Cell<Option<u64>>) -> bool {
        let Variable::Object(object) = item else {
            return false;
        };
        let object = object.borrow();
        let shape = object.shape_id();
        if shape.is_some() && last.get() == shape {
            return true;
        }
        if named && object.is_empty() || !object.keys().all(|key| DotPath::plain(key.as_str())) {
            return false;
        }
        last.set(shape);
        true
    }

    // A physical list can itself contain dynamic children. Named scopes
    // also need a distinct receiver for a null item (it cannot be written).
    fn irregular(leaf: &Leaf<'a>, named: bool, row: Option<usize>) -> bool {
        let live = |len| row.and_then(|at| Self::span(leaf, at, len));
        let last = Cell::new(None);
        let cells = |column: Column<'_>| match column.values {
            Values::Any(values) => {
                row.is_none()
                    || live(values.len()).is_some_and(|(a, b)| {
                        (a..b).any(|i| !column.valid(i) || !Self::plain(&values[i], named, &last))
                    })
            }
            Values::Struct { len, .. } if named && column.validity.is_some() => {
                row.is_none() || live(len).is_some_and(|(a, b)| (a..b).any(|i| !column.valid(i)))
            }
            _ => false,
        };
        match leaf {
            Leaf::Input(input) => input.column.resolved().items().is_some_and(cells),
            Leaf::Typed(array) => match array.store() {
                Store::List { child, .. } => cells(child.column()),
                _ => false,
            },
            Leaf::Records(records) if named => records.nulls().is_some_and(|nulls| {
                row.is_none()
                    || live(records.count()).is_some_and(|(a, b)| !Bits::range(&nulls, a, b, false))
            }),
            _ => false,
        }
    }

    // Classify before issuing a child, including projections whose fields
    // happen to be identical. A scalar can fault on an ordinary name read.
    // Uniform inputs don't allocate a list of parent indices.
    pub(super) fn groups(leaf: &Leaf<'a>, named: bool) -> Vec<Rc<[usize]>> {
        if leaf.len() < 2
            || leaf
                .base()
                .is_some_and(|base| Self::source(base) && !Self::irregular(base, named, None))
        {
            return Vec::new();
        }
        let last = Cell::new(None);
        let class = |row| {
            let Some((base, at)) = Self::origin(leaf, row) else {
                return Source::Objects;
            };
            if Self::source(base) {
                return Source::Native(
                    std::ptr::from_ref(base).cast(),
                    Self::irregular(base, named, Some(at)),
                );
            }
            match base.get(at) {
                Variable::Array(items) => {
                    let objects = items.borrow().iter().all(|v| Self::plain(v, named, &last));
                    if objects {
                        Source::Objects
                    } else {
                        Source::Other
                    }
                }
                _ if named => Source::Other,
                // Invalid/null anonymous receivers have no items. Keep them
                // alongside the ordinary rows, with separate validity.
                _ => Source::Objects,
            }
        };
        let first = class(0);
        let mut ids = ahash::HashMap::default();
        let mut parts = Vec::<Vec<usize>>::new();
        for row in 1..leaf.len() {
            let key = class(row);
            if parts.is_empty() {
                if first == key {
                    continue;
                }
                parts.push((0..row).collect());
                ids.insert(first, 0);
            }
            let id = *ids.entry(key).or_insert_with(|| {
                parts.push(Vec::new());
                parts.len() - 1
            });
            parts[id].push(row);
        }
        parts.into_iter().map(Rc::from).collect()
    }

    fn children(leaf: &Leaf<'a>, projection: Option<&Projection>) -> Option<Data<'a>> {
        match leaf {
            Leaf::Input(input) => Self::native(input.column.resolved(), projection),
            Leaf::Typed(array) => match array.store() {
                Store::List { child, .. } => Some(Data::one("".into(), Leaf::Typed(child.clone()))),
                _ => None,
            },
            Leaf::Records(records) => Some(Self::packed(records, projection)),
            Leaf::List(list) => Some(Data::one("".into(), list.child.clone())),
            _ => None,
        }
    }

    fn span(leaf: &Leaf<'a>, row: usize, len: usize) -> Option<(usize, usize)> {
        let (start, end) = match leaf {
            Leaf::Input(input) => {
                let column = input.column.resolved();
                column.range(row).or_else(|| {
                    (matches!(column.values, Values::List { .. }) && column.valid(row))
                        .then_some((0, 0))
                })?
            }
            Leaf::Typed(array) => match array.store() {
                Store::List { offsets, .. } if array.valid(row) => {
                    (offsets[row] as usize, offsets[row + 1] as usize)
                }
                _ => return None,
            },
            Leaf::Records(records) => records.range(row)?,
            Leaf::List(list) => list.range(row)?,
            _ => return None,
        };
        Some((start.min(len), end.min(len)))
    }

    // A struct list has no object handles for the item shells, even when
    // one of its fields contains an opaque value.
    pub(super) fn fields_only(leaf: &Leaf<'_>) -> bool {
        leaf.base().is_some_and(|base| match base {
            Leaf::Records(_) => true,
            Leaf::Input(input) => input
                .column
                .resolved()
                .items()
                .is_some_and(|child| matches!(child.values, Values::Struct { .. })),
            _ => false,
        })
    }

    pub(super) fn can_forward(leaf: &Leaf<'a>) -> bool {
        Self::fields_only(leaf)
            && leaf
                .base()
                .is_some_and(|base| !Self::irregular(base, true, None))
    }

    // Inspect the selected span of an Any child directly. Asking the list
    // for its value would allocate an array and clone every child handle.
    fn objects<T>(
        leaf: &Leaf<'a>,
        row: usize,
        visit: impl FnOnce(Option<&Variable>, &[Variable]) -> T,
    ) -> Option<T> {
        let (base, at) = Self::origin(leaf, row)?;
        if let Some(child) = base.borrowed().and_then(|col| col.items()) {
            let Values::Any(values) = child.values else {
                return None;
            };
            let (a, b) = Self::span(base, at, values.len())?;
            if child.validity.is_some() && (a..b).any(|i| !child.valid(i)) {
                return None;
            }
            return Some(visit(None, values.get(a..b)?));
        }
        if !base.stable_cells() {
            return None;
        }
        let value = base.get(at);
        let Variable::Array(items) = &value else {
            return None;
        };
        let items = items.borrow();
        Some(visit(Some(&value), &items))
    }

    // Before any store or copy, pack only complete, independent parents.
    // Retain the other physical sources, their original positions and masks.
    // Split sparse layouts before issuing any expression or effect.
    pub(super) fn promote(
        leaf: &Leaf<'a>,
        observed: impl Fn(usize, &super::identity::Handles) -> bool,
    ) -> Option<Leaf<'a>> {
        if Self::fields_only(leaf) {
            return None;
        }
        let mut ends = vec![0i32];
        let mut keep = Vec::new();
        for row in 0..leaf.len() {
            let len = Self::objects(leaf, row, |list, items| {
                super::identity::independent(list, items, |ids| observed(row, ids))
                    .then_some(items.len())
            })
            .flatten();
            if let Some(len) = len {
                ends.push(ends.last()?.checked_add(i32::try_from(len).ok()?)?);
                keep.push(row);
            }
        }
        if keep.is_empty() {
            return None;
        }
        let mut parts = vec![leaf.clone()];
        let mut at = Vec::new();
        let mut pending = vec![(0, keep.len())];
        while let Some((start, end)) = pending.pop() {
            let count = (ends[end] - ends[start]) as usize;
            let mut members = Members::new(count);
            let rows = &keep[start..end];
            if !rows.iter().all(|&row| {
                Self::objects(leaf, row, |_, items| {
                    items.iter().all(|item| members.push(item, |_| true))
                }) == Some(true)
            }) {
                if rows.len() > 1 {
                    let middle = start + rows.len() / 2;
                    pending.extend([(middle, end), (start, middle)]);
                }
                continue;
            }
            let (fields, order) = Self::members(count, members).record_fields();
            let offsets: Vec<_> = ends[start..=end].iter().map(|n| n - ends[start]).collect();
            let records = Leaf::Records(Rc::new(
                Records::new(rows.len(), offsets, Bits::ones(rows.len()), fields, None)
                    .with_order(order),
            ));
            if rows.len() == leaf.len() {
                return Some(records);
            }
            if at.is_empty() {
                at.extend((0..leaf.len()).map(|row| (0, row)));
            }
            for (i, &row) in rows.iter().enumerate() {
                at[row] = (parts.len(), i);
            }
            parts.push(records);
        }
        (!at.is_empty()).then(|| Leaf::stitched(parts, at.into()))
    }

    pub(super) fn singleton(&self, row: usize) -> bool {
        Bits::get(&self.singles, row)
    }

    #[cfg(test)]
    pub fn open(input: &Data<'a>, path: &str, singleton: bool) -> (Self, Vec<usize>) {
        Self::open_fields(&input.read(path), singleton, None, false)
    }

    pub(super) fn open_fields(
        leaf: &Leaf<'a>,
        singleton: bool,
        projection: Option<&Projection>,
        borrow: bool,
    ) -> (Self, Vec<usize>) {
        let rows = leaf.len();
        let mut invalid = Vec::new();
        let mut singles = vec![0; rows.div_ceil(64)];
        let mut untouched = None;
        let present = singleton.then(|| leaf.presence(rows).unwrap_or_else(|| Bits::ones(rows)));
        let mut layout = Layout::new(rows);
        // An effect barrier can keep multiple stitched sources together.
        // Only reuse a child buffer if every active span addresses it.
        let source = leaf.base().or_else(|| {
            let mut bases = (0..rows).filter_map(|i| Self::origin(leaf, i).map(|(base, _)| base));
            let first = bases.next()?;
            bases.all(|next| next.same(first)).then_some(first)
        });
        let native = source.and_then(|base| Self::children(base, projection));
        let typed = native.is_some();
        let mut items = if let Some(children) = native {
            for row in 0..rows {
                let span = Self::origin(leaf, row)
                    .and_then(|(base, at)| Self::span(base, at, children.rows));
                if !layout.push(span) || span.is_none() && !singleton {
                    invalid.push(row);
                }
            }
            children
        } else {
            for row in 0..rows {
                let start = layout.len();
                let size = match leaf.get(row) {
                    Variable::Array(items) => items.borrow().len(),
                    Variable::Object(_) if singleton => {
                        Bits::on(&mut singles, row);
                        1
                    }
                    other => {
                        if !singleton {
                            invalid.push(row);
                        } else if !matches!(other, Variable::Null) {
                            untouched.get_or_insert_with(|| leaf.clone());
                        }
                        layout.push(None);
                        continue;
                    }
                };
                if !layout.push(Some((start, start.saturating_add(size)))) {
                    invalid.push(row);
                }
            }
            Self::dynamic(leaf, &layout, singleton, borrow, projection)
        };
        let (offsets, valid, pick) = layout.finish(items.rows);
        if let Some(pick) = pick {
            items = items.select(&pick);
        }
        if typed && borrow {
            if let Some(root) = items.root().filter(|root| {
                root.base()
                    .and_then(Leaf::borrowed)
                    .is_some_and(|col| matches!(col.values, Values::Any(_)))
            }) {
                let visit = |accept: &mut dyn FnMut(&Variable) -> bool| {
                    if let Some(Column {
                        values: Values::Any(values),
                        validity: None,
                    }) = root.borrowed()
                    {
                        if let Some(values) = values.get(..items.rows) {
                            return values.iter().all(accept);
                        }
                    }
                    (0..items.rows).all(|i| accept(&root.get(i)))
                };
                if let Some(fields) = Self::fields(items.rows, projection, visit) {
                    items = fields;
                }
            }
        }
        let domain = Self {
            items,
            offsets,
            valid,
            singles,
            present,
            untouched,
            staged: Cell::new(false),
            pending: RefCell::default(),
        };
        (domain, invalid)
    }

    fn members(count: usize, members: Members) -> Data<'a> {
        Census::domain("list dynamic fields", count, 0);
        let (fields, order) = members.finish();
        let mut data = Data::from_fields(count, fields);
        data.order = order;
        data
    }

    // A shared object shape resolves field positions once. Populate
    // final Lane buffers directly from those slots, without a temporary
    // matrix of Variables, null masks or a name search per item. No
    // expression has run if a second shape requires general packing.
    fn fields(
        count: usize,
        projection: Option<&Projection>,
        visit: impl Fn(&mut dyn FnMut(&Variable) -> bool) -> bool,
    ) -> Option<Data<'a>> {
        let mut shape = None;
        let mut columns = Vec::new();
        if visit(&mut |item| {
            let Variable::Object(object) = item else {
                return false;
            };
            let object = object.borrow();
            let Some((layout, values)) = object.slots() else {
                return false;
            };
            if let Some(id) = shape {
                if id != layout.id() {
                    return false;
                }
            } else {
                shape = Some(layout.id());
                for (index, key) in layout.keys().iter().enumerate() {
                    let name = key.as_str();
                    if !DotPath::plain(name) {
                        return false;
                    }
                    if projection.is_none_or(|p| p.includes(name)) {
                        columns.push((index, Key::from(name), ColumnBuilder::with_capacity(count)));
                    }
                }
            }
            for (index, _, column) in &mut columns {
                match &values[*index] {
                    Variable::Null => column.push_any(Variable::Null),
                    value => column.push_variable(value.clone()),
                }
            }
            true
        }) {
            Census::domain("list dynamic fields", count, 0);
            Census::domain("list bound slots", columns.len(), 0);
            let fields = columns
                .into_iter()
                .map(|(_, key, column)| (key, Leaf::typed(column.finish())))
                .collect();
            return Some(Data::from_fields(count, fields));
        }
        let mut members = Members::new(count);
        visit(&mut |item| members.push(item, |k| projection.is_none_or(|p| p.includes(k))))
            .then(|| Self::members(count, members))
    }

    fn dynamic(
        leaf: &Leaf<'a>,
        layout: &Layout,
        singleton: bool,
        borrow: bool,
        projection: Option<&Projection>,
    ) -> Data<'a> {
        let count = layout.len();
        let visit = |accept: &mut dyn FnMut(&Variable) -> bool| {
            (0..leaf.len())
                .filter(|&row| layout.valid(row))
                .all(|row| match leaf.get(row) {
                    Variable::Array(items) => items.borrow().iter().all(&mut *accept),
                    object @ Variable::Object(_) if singleton => accept(&object),
                    _ => true,
                })
        };
        if borrow {
            if let Some(fields) = Self::fields(count, projection, visit) {
                return fields;
            }
        }
        // An irregular receiver can fault on a name read. A writable one
        // must keep the same handles across repeated members and calls.
        let mut values = Vec::with_capacity(count);
        visit(&mut |item| {
            values.push(item.clone());
            true
        });
        Census::domain("list item handles", values.len(), size_of::<Variable>());
        Data::whole(values)
    }

    pub(super) fn allow_empty(&mut self, row: usize) {
        Bits::on(&mut self.valid, row);
        if let Some(present) = &mut self.present {
            Bits::on(present, row);
        }
    }

    pub fn range(&self, parent: usize) -> Range<usize> {
        self.offsets.range(parent)
    }

    // A common read-only object does not order two items. Split a
    // request only if one of the shared handles can actually be written.
    // Keep disjoint requests together even when one row has duplicates.
    pub(super) fn conflicts(&self, writes: &[super::effects::Target]) -> Vec<Rc<[usize]>> {
        use super::identity::{self, Handles};
        if self.items.rows <= 1 {
            return Vec::new();
        }
        let candidates = identity::Candidates::new(&self.items, writes);
        if candidates.empty() {
            return Vec::new();
        }
        let mut waves: Vec<Vec<usize>> = Vec::new();
        let mut read = Handles::default();
        let mut changed = Handles::default();
        for row in 0..self.offsets.rows() {
            let mut wave = 0;
            read.clear();
            changed.clear();
            let range = self.range(row);
            if range.len() <= 1 {
                if !waves.is_empty() {
                    waves[0].extend(range);
                }
                continue;
            }
            for item in range {
                let targets = candidates.targets(item);
                let all = identity::handles(&self.items, item);
                if !changed.is_disjoint(&all) || !read.is_disjoint(&targets) {
                    read.clear();
                    changed.clear();
                    wave += 1;
                    if waves.is_empty() {
                        waves.push((0..item).collect());
                    }
                    if waves.len() <= wave {
                        waves.push(Vec::new());
                    }
                }
                changed.extend(targets);
                read.extend(all);
                if !waves.is_empty() {
                    waves[wave].push(item);
                }
            }
        }
        if !waves.is_empty() {
            Census::domain("alias waves", waves.len(), 0);
        }
        waves.into_iter().map(Rc::from).collect()
    }

    pub(super) fn staged(&self) -> bool {
        self.staged.get()
    }

    pub(super) fn parents(&self, parent: &Data<'a>) -> Data<'a> {
        Census::domain("list parent view", self.items.rows, 0);
        parent.select(&Positions::ranges(self.offsets.clone(), None))
    }

    // Bind a named item beside the caller fields. Inject a parent reference
    // only where the item does not declare that field, including explicit null.
    pub fn scope(&self, parent: &Data<'a>, name: &str, owner: Option<&(Key, Key)>) -> Data<'a> {
        Self::wrap(self.parents(parent), self.items.clone(), name, owner)
    }

    pub(super) fn scope_at(
        &self,
        parent: &Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
    ) -> Data<'a> {
        let owners = at.iter().map(|&i| self.offsets.owner(i)).collect();
        Self::wrap(parent.pick(&owners), self.items.pick(at), name, owner)
    }

    fn wrap(
        base: Data<'a>,
        mut items: Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
    ) -> Data<'a> {
        let targets: Option<Rc<[Variable]>> = items
            .root()
            .map(|leaf| (0..items.rows).map(|row| leaf.get(row)).collect());
        if let Some((alias, path)) = owner {
            let original = items.read(alias);
            if let Some(mut present) = original.presence(items.rows) {
                // An explicit null element executes just like any other
                // element. Only objects can accept a synthetic owner.
                if let Some(nulls) = &items.nulls {
                    Bits::or(&mut present, nulls);
                }
                if let Some(values) = &targets {
                    for (row, value) in values.iter().enumerate() {
                        if !value.is_object() {
                            Bits::on(&mut present, row);
                        }
                    }
                }
                if Bits::none(&present) {
                    items = items.overlay(alias, &base.project(path));
                } else if !Bits::full(&present, 0, items.rows) {
                    let at: Rc<[usize]> = (0..items.rows)
                        .filter(|&row| !Bits::get(&present, row))
                        .collect();
                    let injected = items
                        .pick(&at)
                        .overlay(alias, &base.project(path).pick(&at));
                    items.scatter(&at, injected);
                }
            }
        }
        let mut scope = base.overlay(name, &items);
        if let Some(targets) = targets {
            scope.tracking = Some(Tracking {
                name: Key::from(name),
                targets,
                saved: Rc::default(),
            });
        }
        scope
    }

    fn strip(
        &self,
        mut data: Data<'a>,
        owner: Option<&(Key, Key)>,
        at: Option<&Rc<[usize]>>,
    ) -> Data<'a> {
        let Some((alias, _)) = owner else { return data };
        let field = match at {
            Some(rows) => self.items.pick(rows).read(alias),
            None => self.items.read(alias),
        };
        let Some(present) = field.presence(data.rows) else {
            return data;
        };
        if Bits::none(&present) {
            return data.without(alias);
        }
        let injected: Rc<[usize]> = (0..data.rows)
            .filter(|&row| !Bits::get(&present, row))
            .collect();
        if !injected.is_empty() {
            let clean = data.pick(&injected).without(alias);
            data.scatter(&injected, clean);
        }
        data
    }

    fn update(&self, index: usize, updated: Variable) -> Variable {
        let Some(originals) = self.items.root() else {
            return updated;
        };
        let target = originals.get(index);
        let (Variable::Object(receiver), Variable::Object(object)) = (&target, &updated) else {
            return updated;
        };
        if !Rc::ptr_eq(receiver, object) {
            let id = Rc::as_ptr(receiver).cast::<()>();
            let replacement = object.borrow().map_values(|v| {
                if matches!(v, Variable::Object(_) | Variable::Array(_)) && v.reaches_any(&[id]) {
                    v.deep_clone()
                } else {
                    v.clone()
                }
            });
            *receiver.borrow_mut() = replacement;
        }
        target
    }

    // An ordered batch commits ordinary writes before the next batch starts.
    // Recursive snapshots were visible to later cells of this batch, but
    // must not appear in the next sibling's copy of the same owner.
    pub fn stage(
        &self,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
        scope: &Data<'a>,
    ) {
        debug_assert_eq!(scope.rows, at.len());
        if self.items.root().is_none() {
            return;
        }
        let written = self.strip(scope.project(name), owner, Some(at));
        for (index, &item) in at.iter().enumerate() {
            self.update(item, written.row(index));
        }
        if let Some(tracking) = &scope.tracking {
            let mut pending = self.pending.borrow_mut();
            let start = pending.len();
            for saved in tracking.saved.borrow_mut().drain(..).rev() {
                pending.push(saved.swap());
            }
            pending[start..].reverse();
        }
        self.staged.set(true);
    }

    pub fn finish(&self, name: &str, owner: Option<&(Key, Key)>, scope: Data<'a>) -> Leaf<'a> {
        if self.staged.get() {
            for field in self.pending.borrow_mut().drain(..) {
                field.swap();
            }
            return self.collect(self.items.clone());
        }
        self.commit(self.strip(scope.project(name), owner, None))
    }

    // Publish an updated item through the private receiver, if it has one.
    // Typed records have no external handles and keep their column layout.
    pub fn commit(&self, output: Data<'a>) -> Leaf<'a> {
        if self.items.root().is_none() {
            return self.collect(output);
        }
        let values = (0..self.items.rows)
            .map(|row| self.update(row, output.row(row)))
            .collect();
        self.collect(Data::whole(values))
    }

    pub fn collect(&self, output: Data<'a>) -> Leaf<'a> {
        debug_assert_eq!(output.rows, self.items.rows);
        let rows = self.offsets.rows();
        if Bits::none(&self.singles)
            && output.root().is_none()
            && self.present.as_ref().is_none_or(|bits| {
                bits.iter()
                    .zip(&self.valid)
                    .all(|(&present, &valid)| (present & !valid) == 0)
            })
        {
            Census::domain("list record output", output.rows, 0);
            let (fields, order) = output.record_fields();
            let records = Records::new(
                rows,
                self.offsets.ends.clone(),
                self.valid.clone(),
                fields,
                output.nulls,
            )
            .with_order(order);
            return Leaf::Records(Rc::new(records));
        }
        if self.present.is_none() && output.nulls.is_none() {
            if let [(key, child)] = output.fields.as_slice() {
                if key.is_empty() {
                    Census::domain("list value output", output.rows, 0);
                    return List::leaf(
                        child.clone(),
                        self.offsets.ends.clone(),
                        self.valid.clone().into(),
                    );
                }
            }
        }
        if Bits::full(&self.singles, 0, rows) {
            return output.read("");
        }
        // Lists with heterogeneous root types or singleton receivers in the
        // same domain have no single struct layout. Only the result cell is
        // assembled here. The body is never re-executed to obtain another layout.
        Census::domain("list cell output", rows, size_of::<Variable>());
        let values = (0..rows)
            .map(|row| {
                if !Bits::get(&self.valid, row) {
                    return self
                        .untouched
                        .as_ref()
                        .map_or(Variable::Null, |input| input.get(row));
                }
                let range = self.range(row);
                if Bits::get(&self.singles, row) {
                    output.row(range.start)
                } else {
                    Variable::from_array(range.map(|item| output.row(item)).collect())
                }
            })
            .collect();
        let leaf = Leaf::Any(values);
        match &self.present {
            Some(bits) => masked(leaf, bits.clone()),
            None => leaf,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use zen_expression::lane::{Columns, Dictionary};

    #[test]
    fn three_native_levels_compose_noncontiguous_selection_and_empty_ranges() {
        let numbers = [("n", Column::new(Values::I64(&[1, 2, 3])))];
        let number = Column::new(Values::Struct {
            fields: &numbers,
            len: 3,
        });
        let small = [(
            "c",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&number),
            }),
        )];
        let small = Column::new(Values::Struct {
            fields: &small,
            len: 3,
        });
        let large = [(
            "b",
            Column::new(Values::List {
                offsets: &[0, 0, 1, 3],
                child: Dictionary::Column(&small),
            }),
        )];
        let large = Column::new(Values::Struct {
            fields: &large,
            len: 3,
        });
        let input = Columns::new(3).column(
            "a",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&large),
            }),
        );
        let selected = Data::input(&input).pick(&Rc::from([2, 0, 1]));
        let (a, errors) = Domain::open(&selected, "a", false);
        assert!(errors.is_empty());
        let (b, _) = Domain::open(&a.items, "b", false);
        let (c, _) = Domain::open(&b.items, "c", false);
        assert_eq!(
            a.offsets.pairs().collect::<Vec<_>>(),
            [(0, 0), (1, 0), (1, 1)]
        );
        assert_eq!(
            b.offsets.pairs().collect::<Vec<_>>(),
            [(0, 0), (0, 1), (2, 0)]
        );
        assert_eq!(
            c.offsets.pairs().collect::<Vec<_>>(),
            [(1, 0), (2, 0), (2, 1)]
        );
        let inner = c.collect(c.items.clone());
        assert!(inner.records().is_some());
        let middle = b.collect(Data::one("c".into(), inner));
        let result = a.collect(Data::one("b".into(), middle));
        assert_eq!(result.records().unwrap().offsets(), &[0, 1, 3, 3]);
        for row in 0..3 {
            assert_eq!(result.get(row), selected.read("a").get(row));
        }
    }

    #[test]
    fn heterogeneous_receivers_keep_empty_lists_nulls_and_missing_distinct() {
        let input = Data::whole(vec![
            json!({}).into(),
            json!({"m":null}).into(),
            json!({"m":[]}).into(),
            json!({"m":{"v":1}}).into(),
            json!({"m":[null,2,{}]}).into(),
            json!({"m":3}).into(),
        ]);
        let (members, errors) = Domain::open(&input, "m", true);
        assert!(errors.is_empty());
        assert_eq!(members.range(2), 0..0);
        assert_eq!(members.range(4), 1..4);
        let values = members.collect(members.items.clone());
        assert!(!values.present_at(0));
        assert!(values.present_at(1));
        assert_eq!(values.get(1), Variable::Null);
        assert_eq!(values.get(2).to_value(), json!([]));
        assert_eq!(values.get(3).to_value(), json!({"v":1}));
        assert_eq!(values.get(4).to_value(), json!([null, 2, {}]));
        assert_eq!(values.get(5).to_value(), json!(3));
        let (_, invalid) = Domain::open(&input, "m", false);
        assert_eq!(invalid, vec![0, 1, 3, 5]);
    }

    #[test]
    fn ordered_writes_defer_only_the_back_edge() {
        let source = json!({"group":{"members":[{"n":1},{"n":3}]}});
        let data = Data::whole(vec![source.clone().into()]).private();
        let (domain, _) = Domain::open(&data, "group.members", true);
        let owner = (Key::from("group"), Key::from("group"));
        let scope = domain.scope(&data, "item", Some(&owner));
        for i in 0..2 {
            let indices: Rc<[usize]> = Rc::from([i]);
            let mut active = scope.pick(&indices);
            active.write("item.saved".into(), active.read("item.group"));
            assert_eq!(
                active
                    .read("item.saved.members")
                    .get(0)
                    .as_array()
                    .unwrap()
                    .borrow()
                    .len(),
                2
            );
            active.write(
                "item.ok".into(),
                Leaf::Any(Rc::from([Variable::Bool(true)])),
            );
            domain.stage("item", Some(&owner), &indices, &active);
        }
        let output = domain.finish("item", Some(&owner), scope).get(0).to_value();
        assert_eq!(output[0]["saved"], source["group"]);
        assert_eq!(
            output[1]["saved"],
            json!({"members":[{"n":1,"ok":true},{"n":3}]})
        );
        assert!(output[1].get("group").is_none());
    }
}
