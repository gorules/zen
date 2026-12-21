//! A successful, inherited transition can publish its frozen fields directly.
//! Only the matched columns cross into the wire writer. In particular a table
//! row is a tuple of cells, not one object per segment per iteration.
use super::collect::{NodeT, Template};
use super::core::{self, Packing};
use super::native::{self, Kind, Members};
use super::reuse::Fragment;
use super::rows::{keep_edits, write_edits, RowWriter, REFERENCE_FROM};
use super::shape::{ordinal, Order, Pattern, Shape, TablePlan};
use super::value::{self, FastMap, Obj, Val};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, BorrowedScalar, Leaf, Records};
use crate::compiled::runtime::{Event, Sample};
use rust_decimal::Decimal;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(super) enum Publication {
    Results(Fragment),
    Table {
        payload: Payload,
        hits: Vec<u32>,
        ends: Vec<usize>,
    },
}

pub(super) enum Payload {
    Record(Rows),
    List(Rows),
    Unchanged,
    Edits {
        sets: Vec<(String, Cell)>,
        deletes: Vec<String>,
    },
}

pub(super) enum Cell {
    Missing,
    Null,
    Bool(bool),
    Number(Decimal),
    Text(Box<str>),
}

impl Cell {
    fn capture(leaf: &Leaf<'_>, row: usize) -> Option<Self> {
        Some(match leaf.trace_scalar(row, &mut None)? {
            BorrowedScalar::Null => Self::Null,
            BorrowedScalar::Bool(v) => Self::Bool(v),
            BorrowedScalar::Number(v) => Self::Number(v),
            BorrowedScalar::Text(v) => {
                Census::domain("trace table text bytes copied", v.len(), 1);
                Self::Text(v.into())
            }
        })
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Missing => unreachable!("absent field"),
            Self::Null => out.push_str("null"),
            Self::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
            Self::Number(v) => value::write_num(v, out),
            Self::Text(v) => value::write_str(v, out),
        }
    }

    fn value(&self) -> Val {
        match self {
            Self::Missing => unreachable!("absent field"),
            Self::Null => Val::Null,
            Self::Bool(v) => Val::Bool(*v),
            Self::Number(v) => Val::Num(*v),
            Self::Text(v) => Val::str(v),
        }
    }
}

pub(crate) struct Rows {
    shape: Arc<Shape>,
    cells: Vec<Cell>,
    nulls: Vec<bool>,
    orders: Vec<Order>,
    groups: Option<Vec<Range<usize>>>,
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordWrite")
            .field("items", &self.nulls.len())
            .field("fields", &self.shape.heads.len())
            .finish()
    }
}

impl Rows {
    pub(crate) fn capture(leaf: &Leaf<'_>, row: usize) -> Option<Arc<Self>> {
        let (leaf @ Leaf::Records(_), row) = leaf.origin(row)? else {
            return None;
        };
        let rows = Self::list(None, leaf, row)?;
        Census::domain(
            "trace policy record cells",
            rows.cells.len(),
            size_of::<Cell>(),
        );
        Some(Arc::new(rows))
    }

    #[cfg(test)]
    pub(crate) fn variable(&self) -> Variable {
        let width = self.shape.heads.len();
        let items = (0..self.nulls.len())
            .map(|row| {
                if self.nulls[row] {
                    return Variable::Null;
                }
                let fields = &self.cells[row * width..(row + 1) * width];
                let object = Variable::empty_object();
                for i in self.order(row, fields).iter() {
                    let value = match &fields[i] {
                        Cell::Missing => unreachable!("absent field"),
                        Cell::Null => Variable::Null,
                        Cell::Bool(v) => Variable::Bool(*v),
                        Cell::Number(v) => Variable::Number(*v),
                        Cell::Text(v) => Variable::String(v.as_ref().into()),
                    };
                    object.escaped_insert(&self.shape.paths[i], value);
                }
                object
            })
            .collect();
        Variable::from_array(items)
    }

    fn new(shape: Arc<Shape>, len: usize) -> Self {
        Self {
            cells: Vec::with_capacity(len * shape.heads.len()),
            shape,
            nulls: Vec::with_capacity(len),
            orders: Vec::new(),
            groups: None,
        }
    }

    fn list(plan: Option<&TablePlan>, list: &Leaf<'_>, row: usize) -> Option<Self> {
        let (records, start, end, groups) = match list {
            Leaf::Records(records) => {
                let (start, end) = records.range(row)?;
                (records, start, end, None)
            }
            Leaf::List(outer) if !outer.has_lent_cells() => {
                let Leaf::Records(records) = &outer.child else {
                    return None;
                };
                let (a, b) = outer.range(row)?;
                if a == b {
                    return None;
                }
                let mut groups = Vec::with_capacity(b - a);
                let (start, _) = records.range(a)?;
                let mut end = start;
                for i in a..b {
                    let (lo, hi) = records.range(i)?;
                    if lo != end {
                        return None;
                    }
                    groups.push(lo - start..hi - start);
                    end = hi;
                }
                (records, start, end, Some(groups))
            }
            _ => return None,
        };
        let fields = records.fields();
        if fields.iter().any(|(_, field, _)| field.reconstructs_at("")) {
            return None;
        }
        let shape = match plan {
            Some(plan) => plan.bind(None, fields.iter().map(|(path, ..)| path.as_str()))?,
            None => Shape::policy(records)?,
        };
        let orders = shape.orders(records, start, end)?;
        let mut rows = Self::new(shape, end - start);
        rows.orders = orders;
        let nulls = records.nulls();
        rows.groups = groups;
        for i in start..end {
            let null = nulls.as_ref().is_some_and(|bits| Bits::get(bits, i));
            rows.nulls.push(null);
            let order = rows.orders.get(i - start);
            for (field, (_, leaf, mask)) in fields.iter().enumerate() {
                let live = !null && Bits::get(mask, i);
                if !null && order.is_some_and(|o| o.contains(field) != live) {
                    return None;
                }
                rows.cells.push(if live {
                    Cell::capture(leaf, i)?
                } else {
                    Cell::Missing
                });
            }
        }
        Some(rows)
    }

    fn order(&self, row: usize, fields: &[Cell]) -> Order {
        self.orders.get(row).cloned().unwrap_or_else(|| {
            let mut order = Order::default();
            for (i, cell) in fields.iter().enumerate() {
                if !matches!(cell, Cell::Missing) {
                    order.insert(i);
                }
            }
            order
        })
    }

    fn write_item(
        &self,
        row: usize,
        record: bool,
        local: &mut FastMap<Order, Arc<Pattern>>,
        out: &mut String,
    ) {
        if self.nulls[row] {
            return out.push_str("null");
        }
        let width = self.shape.heads.len();
        let fields = &self.cells[row * width..(row + 1) * width];
        let mut order = self.order(row, fields);
        if record && width >= REFERENCE_FROM {
            order.growing();
        }
        self.shape
            .plan(order, local)
            .write_cells(out, |i, out| fields[i].write(out));
    }

    pub(super) fn write_policy(&self, out: &mut String) {
        let mut local = FastMap::default();
        super::v1::policy::list(0..self.nulls.len(), out, |row, out| {
            self.write_item(row, false, &mut local, out);
        });
    }

    // A graph reference may select any wide object in an unpacked
    // publication. Never elide the selector when the source has a matching
    // kind, including dynamically supplied values.
    fn object_candidate(&self, source: &Variable) -> bool {
        if !self.shape.wide() {
            return false;
        }
        let possible = |candidate: &Variable| match candidate {
            Variable::Object(map) => self.shape.candidate(&map.borrow()),
            Variable::Dynamic(_) => true,
            _ => false,
        };
        possible(source)
            || matches!(source, Variable::Object(o) if o.borrow().iter().any(|(_, v)| possible(v)))
    }

    // A root or one immediate child of a source may be referenced. A
    // different first live member disproves equality without constructing
    // the output. A possible match stays with the exact reference selector.
    fn may_reference(&self, source: &Variable) -> bool {
        let count = self.groups.as_ref().map_or(self.nulls.len(), Vec::len);
        if self.object_candidate(source) {
            return true;
        }
        let inner = self
            .groups
            .as_ref()
            .filter(|groups| groups.iter().any(|r| r.len() >= REFERENCE_FROM));
        if count < REFERENCE_FROM && inner.is_none() {
            return false;
        }
        let mut sizes: Option<ahash::HashSet<usize>> = None;
        let mut possible = |candidate: &Variable| {
            let Variable::Array(items) = candidate else {
                return matches!(candidate, Variable::Dynamic(_));
            };
            let items = items.borrow();
            if items.len() >= REFERENCE_FROM {
                if let Some(groups) = inner {
                    let matches = if groups.len() < REFERENCE_FROM {
                        groups.iter().any(|r| r.len() == items.len())
                    } else {
                        sizes
                            .get_or_insert_with(|| groups.iter().map(|r| r.len()).collect())
                            .contains(&items.len())
                    };
                    if matches {
                        return true;
                    }
                }
            }
            if count < REFERENCE_FROM || items.len() != count {
                return false;
            }
            if self.groups.is_some() {
                return matches!(items[0], Variable::Array(_) | Variable::Dynamic(_));
            }
            if self.nulls[0] {
                return matches!(items[0], Variable::Null | Variable::Dynamic(_));
            }
            let Variable::Object(first) = &items[0] else {
                return matches!(items[0], Variable::Dynamic(_));
            };
            let first = first.borrow();
            let Some(first) = Members::bind(&first) else {
                return true;
            };
            self.shape
                .heads
                .iter()
                .zip(&self.cells)
                .all(|(head, cell)| matches!(cell, Cell::Missing) || first.contains(head))
        };
        possible(source)
            || matches!(source, Variable::Object(o) if o.borrow().iter().any(|(_, v)| possible(v)))
    }

    // A packable inner array must be compressed before comparing its
    // parent. Only that case needs actual wire keys in the packer's tree.
    // Never reconstruct a VariableMap or invoke a host conversion here.
    fn tree(&self) -> Val {
        let mut local = FastMap::default();
        let items: Vec<_> = self
            .cells
            .chunks_exact(self.shape.heads.len())
            .enumerate()
            .map(|(row, fields)| {
                if self.nulls[row] {
                    return Val::Null;
                }
                let plan = self.shape.plan(self.order(row, fields), &mut local);
                let mut obj = Obj::default();
                for i in plan.fields() {
                    obj.push_path(self.shape.segments(i), fields[i].value());
                }
                Val::obj(obj)
            })
            .collect();
        match &self.groups {
            Some(groups) => Val::arr(
                groups
                    .iter()
                    .map(|r| Val::arr(items[r.clone()].to_vec()))
                    .collect(),
            ),
            None => Val::arr(items),
        }
    }

    fn needs_sources(&self) -> bool {
        self.shape.wide()
            || self.groups.as_ref().map_or(self.nulls.len(), Vec::len) >= REFERENCE_FROM
            || self
                .groups
                .as_ref()
                .is_some_and(|groups| groups.iter().any(|r| r.len() >= REFERENCE_FROM))
    }

    pub(super) fn write(&self, list: bool, out: &mut String) {
        let width = self.shape.heads.len();
        Census::domain("trace encoded table tuples", self.nulls.len(), 0);
        if self
            .groups
            .as_ref()
            .is_some_and(|groups| groups.iter().any(|r| r.len() >= core::PACK_MIN))
        {
            Census::domain("trace nested table pack rows", self.nulls.len(), 0);
            return value::write_json(&core::pack(&self.tree()), out);
        }
        if !list || self.groups.is_none() && self.nulls.len() < core::PACK_MIN {
            let mut local = FastMap::default();
            if !list {
                return self.write_item(0, true, &mut local, out);
            }
            out.push('[');
            for row in 0..self.nulls.len() {
                if row > 0 {
                    out.push(',');
                }
                self.write_item(row, false, &mut local, out);
            }
            out.push(']');
            Census::domain("trace table literal rows", self.nulls.len(), 0);
            return;
        }
        // One live leaf needs no tuple container, including explicit nulls.
        let scalar = width == 1 && !self.cells.iter().any(|v| matches!(v, Cell::Missing));
        let mut shapes = Patterns {
            shape: &self.shape,
            scalar,
            sparse: FastMap::default(),
            written: 0,
            grouped: self.groups.is_some(),
        };
        // Tuple ordinals are internal to the packer. Its Rc keys stay on the
        // writing thread, outside the shared template and frozen document.
        thread_local! {
            static KEYS: std::cell::RefCell<Vec<Rc<str>>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let items: Vec<_> = if scalar {
            self.cells.iter().map(Cell::value).collect()
        } else {
            let regroup = self.shape.interleaved || !self.orders.is_empty();
            KEYS.with_borrow_mut(|keys| {
                let from = keys.len();
                keys.extend((from..width).map(ordinal));
                self.cells
                    .chunks_exact(width)
                    .enumerate()
                    .map(|(row, fields)| {
                        if self.nulls[row] {
                            return Val::Null;
                        }
                        let mut obj = Obj::with_capacity(width);
                        if !regroup {
                            for (key, cell) in keys.iter().zip(fields) {
                                if !matches!(cell, Cell::Missing) {
                                    obj.push_unique(key.clone(), cell.value());
                                }
                            }
                            return Val::obj(obj);
                        }
                        let order = self.order(row, fields);
                        for i in self.shape.plan(order, &mut shapes.sparse).fields() {
                            obj.push_unique(keys[i].clone(), fields[i].value());
                        }
                        Val::obj(obj)
                    })
                    .collect()
            })
        };
        let items = if let Some(groups) = &self.groups {
            groups
                .iter()
                .map(|r| Val::arr(items[r.clone()].to_vec()))
                .collect()
        } else {
            items
        };
        let packed = (items.len() >= core::PACK_MIN)
            .then(|| {
                let hashes: Vec<_> = items.iter().map(core::hash_of).collect();
                let lens: Vec<_> = items.iter().map(|v| shapes.len(v)).collect();
                core::pack_projected(&items, &hashes, &lens, |d| shapes.len(d))
            })
            .flatten();
        let mut first = true;
        let mut comma = |out: &mut String| {
            if !first {
                out.push(',');
            }
            first = false;
        };
        let number = |v: usize, out: &mut String| out.push_str(itoa::Buffer::new().format(v));
        match packed {
            Some(Packing::Runs(runs)) => {
                out.push_str("{\"$runs\":[");
                for (i, count, change) in runs {
                    comma(out);
                    out.push('[');
                    shapes.write(&items[i], out);
                    if count > 1 {
                        out.push(',');
                        number(count, out);
                    }
                    if let Some(change) = change {
                        out.push(',');
                        shapes.write(&change, out);
                    }
                    out.push(']');
                }
                out.push_str("]}");
            }
            Some(Packing::Pick(values, at)) => {
                out.push_str("{\"$pick\":[");
                for i in values {
                    comma(out);
                    shapes.write(&items[i], out);
                }
                out.push_str("],\"at\":[");
                for (j, i) in at.into_iter().enumerate() {
                    if j > 0 {
                        out.push(',');
                    }
                    number(i, out);
                }
                out.push_str("]}");
            }
            None => {
                out.push('[');
                for v in &items {
                    comma(out);
                    shapes.write(v, out);
                }
                out.push(']');
            }
        }
        Census::domain("trace table literal rows", shapes.written, 0);
    }
}

// Price the punctuation and key text once per ordered set of live fields.
// A numeric step can omit unchanged members at any level.
struct Patterns<'s> {
    shape: &'s Shape,
    scalar: bool,
    sparse: FastMap<Order, Arc<Pattern>>,
    written: usize,
    grouped: bool,
}

impl Patterns<'_> {
    fn plan(&mut self, value: &Val) -> Option<&Pattern> {
        let mut order = Order::default();
        if self.scalar {
            order.insert(0);
        } else if let Val::Obj(o) = value {
            for key in o.keys() {
                order.insert(key[1..].parse().expect("internal table ordinal"));
            }
        } else {
            return None;
        }
        Some(self.shape.plan(order, &mut self.sparse))
    }

    fn len(&mut self, value: &Val) -> usize {
        if self.grouped {
            return match value {
                Val::Arr(a) => {
                    2 + a.len().saturating_sub(1) + a.iter().map(|v| self.row_len(v)).sum::<usize>()
                }
                Val::Obj(o) => {
                    2 + o.len().saturating_sub(1)
                        + o.iter()
                            .map(|(k, v)| value::js_str_quoted_len(k) + 1 + self.row_len(v))
                            .sum::<usize>()
                }
                _ => unreachable!("group or sparse group step"),
            };
        }
        self.row_len(value)
    }

    fn row_len(&mut self, value: &Val) -> usize {
        match value {
            Val::Obj(o) => {
                self.plan(value).unwrap().len + o.values().map(value::json_len).sum::<usize>()
            }
            _ => self.plan(value).map_or(0, |p| p.len) + value::json_len(value),
        }
    }

    fn write(&mut self, v: &Val, out: &mut String) {
        if !self.grouped {
            return self.row(v, out);
        }
        match v {
            Val::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    self.row(v, out);
                }
                out.push(']');
            }
            Val::Obj(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    value::write_str(k, out);
                    out.push(':');
                    self.row(v, out);
                }
                out.push('}');
            }
            _ => unreachable!("group or sparse group step"),
        }
    }

    fn row(&mut self, v: &Val, out: &mut String) {
        self.written += 1;
        let Some(plan) = self.plan(v) else {
            return out.push_str("null");
        };
        plan.write(v, out);
    }
}

// Select a list from the *published* snapshot. An expression can also
// prove an exact in-place array replacement by verifying every item.
fn list_field<'s, 'a>(
    node: &NodeT,
    event: &'s Event<'_, 'a>,
    input: Option<&Variable>,
) -> Option<(&'s Leaf<'a>, usize)> {
    let physical = node.physical.as_deref().unwrap_or_default();
    let replace = node.kind == Kind::Expression
        && node.pass
        && DotPath::plain(physical)
        && node.items_at == node.at
        && matches!(node.at.as_deref(), Some([key]) if key.as_ref() == physical)
        && physical != "$nodes";
    if replace {
        if let Some(list) = event.output.committed_list(&event.input, physical) {
            let Variable::Object(old) = input? else {
                return None;
            };
            Members::bind(&old.borrow())?;
            return Some(list);
        }
    }
    let (fields, row, prefix, overlay) = event.output.publication(&event.input)?;
    if prefix.is_some_and(|p| p != physical || overlay != node.pass) || overlay && !node.pass {
        return None;
    }
    let key = if prefix.is_some() { "" } else { physical };
    if (overlay || !node.pass) && fields.len() != 1 {
        return None;
    }
    let target = fields.first_slot(key)?;
    let list = &fields[target].1;
    if fields.last_slot(key)? != target || !list.present_at(row) {
        return None;
    }
    if node.pass {
        let Variable::Object(old) = input? else {
            return None;
        };
        let old = old.borrow();
        let old = Members::bind(&old)?;
        let collision = old.contains(node.at.as_deref()?.first()?);
        if (collision && !replace) || (replace && list.lent_row(row).is_some()) {
            return None;
        }
        if !overlay {
            let mut kept = 0;
            for (slot, (name, value)) in fields.iter().enumerate() {
                if slot == target || !value.present_at(row) {
                    continue;
                }
                if !DotPath::plain(name)
                    || fields.first_slot(name) != Some(slot)
                    || !old
                        .get(name)
                        .is_some_and(|v| native::stable_equal(v, &value.materialize(row)))
                {
                    return None;
                }
                kept += 1;
            }
            if kept + usize::from(collision) != old.len() {
                return None;
            }
        }
    }
    list.origin(row)
}

// A nested table and its callers can expose the very same collected
// output under different prefixes. Keep the unwrapped value separate
// from the winning wire edit. Only the value crosses a return boundary.
#[derive(Clone)]
pub(super) struct Collection {
    body: Arc<Collected>,
    at: Vec<Arc<str>>,
    // Only a complete body and path can be a caller's entire return.
    // An inherited wrapper also contains fields from this invocation.
    wrapper: Wrapper,
}

#[derive(Clone)]
enum Wrapper {
    Literal,
    Patch(String),
    Inherited { open: String, close: usize },
}

enum Contents {
    Table(Rows),
    Items(Vec<Collection>),
}

struct Collected {
    contents: Contents,
    encoded: OnceLock<String>,
}

impl Contents {
    fn needs_sources(&self) -> bool {
        match self {
            Self::Table(rows) => rows.needs_sources(),
            Self::Items(items) => {
                items.len() >= REFERENCE_FROM
                    || items.iter().any(|item| item.body.contents.needs_sources())
            }
        }
    }

    fn may_reference(&self, source: &Variable) -> bool {
        match self {
            Self::Table(rows) => rows.may_reference(source),
            Self::Items(items) => {
                let possible = |v: &Variable| match v {
                    Variable::Array(a) => a.borrow().len() == items.len(),
                    Variable::Dynamic(_) => true,
                    _ => false,
                };
                items.len() >= REFERENCE_FROM
                    && (possible(source)
                        || matches!(source, Variable::Object(o) if o.borrow().iter().any(|(_, v)| possible(v))))
                    || items
                        .iter()
                        .any(|item| item.body.contents.may_reference(source))
            }
        }
    }

    fn tree(&self) -> Val {
        match self {
            Self::Table(rows) => rows.tree(),
            Self::Items(items) => Val::arr(items.iter().map(Collection::tree).collect()),
        }
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Table(rows) => rows.write(true, out),
            Self::Items(items) if items.len() >= core::PACK_MIN => {
                value::write_json(&core::pack(&self.tree()), out)
            }
            Self::Items(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.emit(false, out);
                }
                out.push(']');
            }
        }
    }
}

impl Collection {
    fn new(contents: Contents) -> Self {
        Self {
            body: Arc::new(Collected {
                contents,
                encoded: OnceLock::new(),
            }),
            at: Vec::new(),
            wrapper: Wrapper::Literal,
        }
    }

    pub fn table(node: &NodeT, event: &Event<'_, '_>, input: &Variable) -> Option<Self> {
        if !(node.looped || node.multiple) {
            return None;
        }
        let (list, row) = list_field(node, event, node.pass.then_some(input))?;
        let rows = Rows::list(Some(node.table.as_deref()?), list, row)?;
        Some(Self::new(Contents::Table(rows)))
    }

    // Accumulate in fact order as each child finishes. A missing or
    // unproved item leaves a gap, so no suffix can complete this return.
    pub fn returned<'a>(
        node: &NodeT,
        event: &Event<'_, 'a>,
        call: &super::chain::Series,
        terminal: &Sample<'a>,
        i: usize,
        items: &mut Vec<Self>,
    ) -> Option<Self> {
        use super::bound::Output;
        use super::chain::Edit;
        if items.len() != i {
            return None;
        }
        let [.., value, end] = &*call.tail else {
            return None;
        };
        let Edit::Bound(bound) = &value.edit else {
            return None;
        };
        let Output::Collection(item) = &bound.output else {
            return None;
        };
        if matches!(&item.wrapper, Wrapper::Inherited { .. }) {
            Census::domain("trace inherited collection returns", 1, 0);
            return None;
        }
        let count = event.facts.len();
        if !matches!(&end.edit, Edit::Output)
            || !event.output.returns_collection(
                terminal,
                node.pass.then_some(&event.input),
                node.physical.as_deref(),
                node.looped.then_some((i, count)),
            )
        {
            return None;
        }
        if !node.looped {
            return Some(item.as_ref().clone());
        }
        if i == 0 {
            items.reserve(count);
        }
        items.push(item.as_ref().clone());
        (items.len() == count).then(|| Self::new(Contents::Items(std::mem::take(items))))
    }

    // For a fresh chain of singleton objects all candidates share this
    // exact array. Cancel it and price the wrapper and any deletions.
    pub fn bind(
        mut self,
        node: &NodeT,
        input: &Variable,
        request: Option<&Variable>,
        guarded: &mut usize,
        capture: &mut super::bound::Capture,
        event: &Event<'_, '_>,
    ) -> Option<Self> {
        let path = node.at.as_deref().unwrap_or_default();
        if node.pass && (path.is_empty() || !input.is_object()) {
            return None;
        }
        if path.iter().any(|name| {
            name.starts_with('$') || name.is_empty() || value::array_index(name).is_some()
        }) {
            return None;
        }
        self.at.splice(..0, path.iter().cloned());
        if matches!(input, Variable::Dynamic(_)) {
            return None;
        }
        if let (Some(first), Variable::Object(object)) = (self.at.first(), input) {
            if Members::bind(&object.borrow())?.contains(first) {
                return None;
            }
        } else if self.at.is_empty() && matches!(input, Variable::Array(_)) {
            return None;
        }
        if self.body.contents.needs_sources() {
            let request = request?;
            if self.body.contents.may_reference(request) || self.body.contents.may_reference(input)
            {
                return None;
            }
            *guarded += 1;
        }
        self.wrapper =
            if node.pass && matches!(input, Variable::Object(o) if !o.borrow().is_empty()) {
                // An overlay installs the new root after all existing members.
                // A separately captured Data can prove a patch without proving
                // that order. Only the literal needs the insertion position.
                let appended = node.kind == Kind::Decision
                    || event.output.publication(&event.input).is_some_and(
                        |(fields, row, _, overlay)| {
                            if overlay {
                                return true;
                            }
                            let Variable::Object(old) = input else {
                                return false;
                            };
                            let old = old.borrow();
                            let order = old
                                .iter()
                                .map(|(key, _)| key.as_str())
                                .chain(node.physical.as_deref());
                            fields
                                .iter()
                                .filter(|(_, leaf)| leaf.present_at(row))
                                .map(|(key, _)| key.as_ref())
                                .eq(order)
                        },
                    );
                Self::added(&self.at, input, request, guarded, capture, appended)?
            } else {
                Self::wrapper(&self.at, input).map_or(Wrapper::Literal, Wrapper::Patch)
            };
        if node.kind == Kind::Table {
            let Contents::Table(rows) = &self.body.contents else {
                unreachable!()
            };
            Census::domain(
                "trace table cells captured",
                rows.cells.len(),
                size_of::<Cell>(),
            );
        } else {
            Census::domain("trace table returns shared", 1, 0);
        }
        Some(self)
    }

    fn literal_len(path: &[Arc<str>]) -> usize {
        let mut quoted = String::new();
        for key in path {
            value::write_str(key, &mut quoted);
        }
        quoted.len() + 3 * path.len()
    }

    fn edit(path: &[Arc<str>], tag: &[&str], deletes: &[String]) -> String {
        let mut out = String::from("{");
        let sets = [(core::to_ptr(path), ())];
        super::rows::write_edits(tag, deletes, &sets, &mut out, |_, _| true);
        out
    }

    // diff_objects sees only an addition, so the empty base is dominated.
    // Both alternatives emit precisely the same array with the same
    // reference sources. Price only the surrounding object and prior keys.
    fn added(
        path: &[Arc<str>],
        input: &Variable,
        request: Option<&Variable>,
        guarded: &mut usize,
        capture: &mut super::bound::Capture,
        appended: bool,
    ) -> Option<Wrapper> {
        let Variable::Object(o) = input else {
            return None;
        };
        let fields = o.borrow();
        // bind() has already proved the inherited input's membership.
        let width = fields.len() + 1;
        if fields.iter().any(|(key, _)| key.starts_with('$')) {
            return None;
        }
        if width >= REFERENCE_FROM {
            // The complete inherited object can itself be a reference.
            let possible = |value: &Variable| match value {
                Variable::Object(map) => {
                    let map = map.borrow();
                    map.len() == width && Members::bind(&map).is_none_or(|m| m.contains(&path[0]))
                }
                Variable::Dynamic(_) => true,
                _ => false,
            };
            for source in [request?, input] {
                if possible(source)
                    || matches!(source, Variable::Object(o)
                    if o.borrow().iter().any(|(_, value)| possible(value)))
                {
                    return None;
                }
            }
            *guarded += 1;
        }
        let mut patch = Self::edit(path, &[], &[]);
        let literal = Self::literal_len(path);
        let minimum = fields.iter().fold(literal, |size, (key, value)| {
            let bytes = match value {
                Variable::Number(_) => 1,
                Variable::Null | Variable::Bool(_) => 4,
                Variable::Array(a) if a.borrow().len() > 1 => 5,
                Variable::String(_) | Variable::Object(_) | Variable::Array(_) => 2,
                Variable::Dynamic(_) => 1,
            };
            size + key.len() + 4 + bytes
        });
        if minimum <= patch.len() {
            // Only a genuinely close race needs the inherited bytes.
            // Narrow shaped additions retain the old insertion order.
            if !appended || fields.shape().is_none() || width >= REFERENCE_FROM {
                return None;
            }
            let mut open = String::new();
            capture.detach(input)?.write(&mut open);
            Census::domain("trace inherited wrapper bytes priced", open.len(), 1);
            if literal + open.len() - 1 <= patch.len() {
                open.pop();
                for (i, key) in path.iter().enumerate() {
                    open.push(if i == 0 { ',' } else { '{' });
                    value::write_str(key, &mut open);
                    open.push(':');
                }
                Census::domain("trace inherited table literals", 1, 0);
                return Some(Wrapper::Inherited {
                    open,
                    close: path.len(),
                });
            }
        }
        patch.truncate(patch.len() - 2);
        Census::domain("trace inherited table patches", 1, 0);
        Some(Wrapper::Inherited {
            open: patch,
            close: 2,
        })
    }

    fn wrapper(path: &[Arc<str>], input: &Variable) -> Option<String> {
        if path.len() <= 1 {
            return None;
        }
        let literal = Self::literal_len(path);
        // Even a bare $set cannot win on a tie. The input candidate
        // deletes *every* unrelated key. Only the empty input may omit
        // those deletions without selecting a different base.
        let mut best = Self::edit(path, &[], &[]);
        if best.len() >= literal {
            return None;
        }
        match input {
            Variable::Object(map) if map.borrow().is_empty() => {}
            _ => {
                best = Self::edit(path, &[r#""$from":"empty""#], &[]);
                if let Variable::Object(map) = input {
                    let mut deletes: Vec<String> = map
                        .borrow()
                        .iter()
                        .map(|(name, _)| {
                            let mut path = String::new();
                            core::escape_seg(name, &mut path);
                            path
                        })
                        .collect();
                    deletes.sort_unstable();
                    let edited = Self::edit(path, &[], &deletes);
                    if edited.len() <= best.len() {
                        best = edited;
                    }
                }
            }
        }
        if best.len() >= literal {
            return None;
        }
        best.truncate(best.len() - 2);
        Some(best)
    }

    pub fn object(&self) -> bool {
        !self.at.is_empty()
    }

    fn tree(&self) -> Val {
        self.at
            .iter()
            .rev()
            .fold(self.body.contents.tree(), |v, key| {
                let mut obj = Obj::with_capacity(1);
                obj.push_unique(Rc::from(key.as_ref()), v);
                Val::obj(obj)
            })
    }

    pub fn emit(&self, edit: bool, out: &mut String) {
        let close = match (&self.wrapper, edit) {
            (Wrapper::Patch(open), true) => {
                out.push_str(open);
                2
            }
            (Wrapper::Inherited { open, close }, true) => {
                out.push_str(open);
                *close
            }
            (Wrapper::Inherited { .. }, false) => unreachable!("partial collection return"),
            _ => {
                for key in &self.at {
                    out.push('{');
                    value::write_str(key, out);
                    out.push(':');
                }
                self.at.len()
            }
        };
        if Arc::strong_count(&self.body) == 1 {
            self.body.contents.write(out);
        } else {
            let body = self.body.encoded.get_or_init(|| {
                let mut body = String::new();
                self.body.contents.write(&mut body);
                body
            });
            Census::domain("trace collection wire bytes copied", body.len(), 1);
            out.push_str(body);
        }
        out.extend(std::iter::repeat_n('}', close));
    }
}

impl Payload {
    // Compare the actual before/after directories, never the declared
    // outputs or rule hits. A missing field, a present null and a null
    // receiver all have different edits. Physical slot order may differ.
    fn record_edits(
        plan: &TablePlan,
        node: &NodeT,
        before: &Records<'_>,
        after: &Records<'_>,
        prior: Range<usize>,
        current: Range<usize>,
    ) -> Option<Self> {
        let old = before.fields();
        let fields = after.fields();
        let shape = plan.bind(None, fields.iter().map(|(name, ..)| name.as_str()))?;
        let orders = shape.orders(after, current.start, current.end)?;
        let old_orders = if std::ptr::eq(old, before.ordered_fields()) {
            Vec::new()
        } else {
            Shape::policy(before)?.orders(before, prior.start, prior.end)?
        };
        let mut matched = 0;
        let mut slots = Vec::with_capacity(fields.len());
        for (key, right, _) in fields {
            let slot = before.descriptor.record_slot(old, key.as_str());
            if right.reconstructs_at("") || slot.is_some_and(|j| old[j].1.reconstructs_at("")) {
                return None;
            }
            matched += usize::from(slot.is_some());
            slots.push(slot);
        }
        // An entire missing column can hide a subtree deletion. Keep that
        // case, and changes of receiver kind, with the explicit writer.
        if matched != old.len() {
            return None;
        }
        let nulls = after.nulls();
        let old_nulls = before.nulls();
        let path = core::to_ptr(node.at.as_deref()?);
        let count = current.len();
        let mut literal = 1 + count.max(1);
        let mut edits = 0;
        let mut sets = Vec::new();
        let mut deletes = Vec::new();
        let mut inspected = 0;
        let mut comparisons = 0;
        let proved = (|| {
            for (i, (l, r)) in prior.zip(current).enumerate() {
                let null = nulls.as_ref().is_some_and(|bits| Bits::get(bits, r));
                if null != old_nulls.as_ref().is_some_and(|bits| Bits::get(bits, l)) {
                    return None;
                }
                if null {
                    literal += 4;
                    continue;
                }
                let start = sets.len() + deletes.len();
                let mut item = 1;
                let mut cost = 0;
                let mut kept = false;
                for (j, ((_, right, mask), &slot)) in fields.iter().zip(&slots).enumerate() {
                    inspected += 1;
                    let live = Bits::get(mask, r);
                    let was = slot.is_some_and(|k| Bits::get(&old[k].2, l));
                    if orders.get(i).is_some_and(|o| o.contains(j) != live)
                        || slot.is_some_and(|k| {
                            old_orders.get(i).is_some_and(|o| o.contains(k) != was)
                        })
                    {
                        return None;
                    }
                    if !live && !was {
                        continue;
                    }
                    let key = &shape.heads[j];
                    let (mut a, mut b) = (None, None);
                    let previous = if was {
                        Some(old[slot?].1.trace_scalar(l, &mut a)?)
                    } else {
                        None
                    };
                    if live {
                        // The new scalar costs exactly the same in a $set
                        // and a literal, so cancel it on both sides. Charge
                        // just one byte for each retained scalar.
                        item += key.len() + 4;
                        let value = right.trace_scalar(r, &mut b)?;
                        if let Some(previous) = previous {
                            comparisons += 1;
                            if previous == value {
                                kept = true;
                                item += 1;
                                continue;
                            }
                        }
                    }
                    let mut pointer = String::with_capacity(path.len() + key.len() + 8);
                    pointer.push_str(&path);
                    pointer.push('/');
                    pointer.push_str(itoa::Buffer::new().format(i));
                    core::escape_seg(key, &mut pointer);
                    if live {
                        cost += pointer.len() + 4;
                        sets.push((pointer, j, r));
                    } else {
                        cost += pointer.len() + 3;
                        deletes.push(pointer);
                    }
                }
                let item = item.max(2);
                if sets.len() + deletes.len() > start + 1
                    && !keep_edits(
                        path.len() + 1 + itoa::Buffer::new().format(i).len(),
                        item,
                        cost,
                        kept,
                    )
                {
                    return None;
                }
                literal += item;
                edits += cost;
            }
            (sets.len() + deletes.len() <= 1 || keep_edits(path.len(), literal, edits, false))
                .then_some(())
        })();
        Census::domain("trace table cells inspected", inspected, 0);
        Census::domain("trace table scalar comparisons", comparisons, 0);
        proved?;
        Census::domain("trace table prior cell slots", count * old.len(), 0);
        if sets.is_empty() && deletes.is_empty() {
            return Some(Self::Unchanged);
        }
        // V1 sorts escaped pointers lexically, including numeric ordinals.
        // Detach only the winning scalar values, after both price checks.
        sets.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        deletes.sort_unstable();
        let sets = sets
            .into_iter()
            .map(|(pointer, j, r)| Some((pointer, Cell::capture(&fields[j].1, r)?)))
            .collect::<Option<_>>()?;
        Some(Self::Edits { sets, deletes })
    }

    // Compare the frozen spans before owning a value. Flat mapped records
    // can prove a set of scalar edits. Nested records require equal masks
    // and at most one change to preserve every ancestor.
    pub(super) fn list<'a>(
        plan: &TablePlan,
        node: &NodeT,
        list: &Leaf<'a>,
        row: usize,
        old: Option<(&Leaf<'a>, usize)>,
    ) -> Option<Self> {
        let replace = || Rows::list(Some(plan), list, row).map(Self::List);
        let Some((leaf, at)) = old else {
            return replace();
        };
        let (Leaf::Records(before), at) = leaf.origin(at)? else {
            return None;
        };
        let Leaf::Records(after) = list else {
            return None;
        };
        let (a, b) = before.range(at)?;
        let (start, end) = after.range(row)?;
        if b - a != end - start {
            return replace();
        }
        if node.looped && before.plain_fields() && after.plain_fields() {
            return Self::record_edits(plan, node, before, after, a..b, start..end);
        }
        let fields = after.fields();
        if before.fields().len() != fields.len()
            || before
                .fields()
                .iter()
                .zip(fields)
                .any(|((key, left, _), (name, right, _))| {
                    key != name || left.reconstructs_at("") || right.reconstructs_at("")
                })
        {
            return None;
        }
        let shape = plan.bind(None, fields.iter().map(|(name, ..)| name.as_str()))?;
        let span = (end - start) * fields.len();
        let mut inspected = 0;
        let mut comparisons = 0;
        let result = (|| {
            let old_nulls = before.nulls();
            let nulls = after.nulls();
            let null = |i| nulls.as_ref().is_some_and(|mask| Bits::get(mask, i));
            if (old_nulls.is_some() || nulls.is_some())
                && (a..b).zip(start..end).any(|(l, r)| {
                    old_nulls.as_ref().is_some_and(|mask| Bits::get(mask, l)) != null(r)
                })
            {
                return None;
            }
            let old_orders = shape.orders(before, a, b)?;
            let orders = shape.orders(after, start, end)?;
            let mut changed = None;
            for (j, ((_, left, lm), (_, right, rm))) in
                before.fields().iter().zip(fields).enumerate()
            {
                let shared = a == start && left.same(right) && left.known_scalar();
                if shared && Rc::ptr_eq(lm, rm) && old_orders.is_empty() && orders.is_empty() {
                    continue;
                }
                for (i, (l, r)) in (a..b).zip(start..end).enumerate() {
                    if null(r) {
                        continue;
                    }
                    inspected += 1;
                    let live = Bits::get(rm, r);
                    if live != Bits::get(lm, l)
                        || old_orders
                            .get(i)
                            .is_some_and(|order| order.contains(j) != live)
                        || orders.get(i).is_some_and(|order| order.contains(j) != live)
                    {
                        return None;
                    }
                    if !live || shared {
                        continue;
                    }
                    let (mut old, mut new) = (None, None);
                    let previous = left.trace_scalar(l, &mut old)?;
                    let current = right.trace_scalar(r, &mut new)?;
                    comparisons += 1;
                    if previous != current && changed.replace((i, j)).is_some() {
                        return None;
                    }
                }
            }
            Some(changed)
        })();
        Census::domain("trace table cells inspected", inspected, 0);
        Census::domain("trace table scalar comparisons", comparisons, 0);
        let changed = result?;
        Census::domain("trace table prior cells compared", span, 0);
        let Some((i, j)) = changed else {
            return Some(Self::Unchanged);
        };
        let mut pointer = core::to_ptr(node.at.as_deref()?);
        pointer.push('/');
        pointer.push_str(itoa::Buffer::new().format(i));
        for segment in shape.segments(j) {
            core::escape_seg(segment, &mut pointer);
        }
        let value = Cell::capture(&fields[j].1, start + i)?;
        Some(Self::Edits {
            sets: vec![(pointer, value)],
            deletes: Vec::new(),
        })
    }

    pub(super) fn write(&self, node: &NodeT, out: &mut String) {
        if matches!(self, Self::Unchanged) {
            Census::domain("trace table unchanged lists", 1, 0);
            return;
        }
        out.push_str(",\"output\":");
        match self {
            Self::Record(rows) => rows.write(false, out),
            Self::List(rows) => {
                let plan = node.table.as_ref().expect("published table");
                out.push_str(&plan.open);
                rows.write(true, out);
                out.push_str(&plan.close);
            }
            Self::Edits { sets, deletes } => {
                let count = sets.len() + deletes.len();
                if count == 1 {
                    Census::domain("trace table single edits", 1, 0);
                } else {
                    Census::domain("trace table grouped edits", count, 0);
                }
                out.push('{');
                write_edits(&[], deletes, sets, out, |value, out| {
                    value.write(out);
                    true
                });
            }
            Self::Unchanged => unreachable!(),
        }
    }
}

impl Publication {
    pub fn project<'a>(
        template: &Template,
        node: &NodeT,
        event: &Event<'_, 'a>,
        previous: &Event<'_, 'a>,
        state: &mut super::batch::Projection<'_, '_>,
        request: Option<super::batch::Request<'_, 'a>>,
    ) -> Option<Self> {
        let reader = &mut state.reader;
        let input = |reader: &mut crate::compiled::runtime::Reader| {
            node.pass.then(|| match request {
                Some(r) if r.owns(&event.input) => r.get().clone(),
                _ => reader.get(&event.input),
            })
        };
        match node.kind {
            Kind::Table => {
                // Direct tables only. Nested rows may prefer an alternative
                // source or an edit to the caller's input, even on success.
                let request = request?;
                let plan = node.table.as_deref()?;
                let payload = if node.looped || node.multiple {
                    let change = node
                        .pass
                        .then(|| {
                            event
                                .output
                                .list_change(&event.input, node.physical.as_deref()?)
                        })
                        .flatten();
                    let ((list, row), old) = match change {
                        Some(changed) => changed,
                        None => {
                            let input = input(reader);
                            (list_field(node, event, input.as_ref())?, None)
                        }
                    };
                    let payload = Payload::list(plan, node, list, row, old)?;
                    if let Payload::List(rows) = &payload {
                        if rows.needs_sources()
                            && (rows.may_reference(request.get())
                                || !request.owns(&previous.output)
                                    && rows.may_reference(&reader.get(&previous.output)))
                        {
                            return None;
                        }
                    }
                    payload
                } else {
                    let (fields, row, prefix, overlay) = event.output.publication(&event.input)?;
                    if overlay {
                        return None;
                    }
                    let shape = plan.bind(prefix, fields.iter().map(|(path, _)| path.as_ref()))?;
                    let mut rows = Rows::new(shape, 1);
                    rows.nulls.push(false);
                    for (_, leaf) in fields {
                        rows.cells.push(if leaf.present_at(row) {
                            Cell::capture(leaf, row)?
                        } else {
                            Cell::Missing
                        });
                    }
                    if rows.shape.wide()
                        && (rows.object_candidate(request.get())
                            || !request.owns(&previous.output)
                                && rows.object_candidate(&reader.get(&previous.output)))
                    {
                        return None;
                    }
                    Payload::Record(rows)
                };
                let mut hits = Vec::with_capacity(event.facts.len());
                let mut ends = Vec::new();
                if node.looped {
                    ends.reserve(event.facts.len());
                }
                for fact in event.facts.iter() {
                    if fact.skipped || fact.children.is_some() || fact.host.is_some() {
                        return None;
                    }
                    for &rule in fact
                        .hits
                        .iter()
                        .take(if node.multiple { usize::MAX } else { 1 })
                    {
                        node.rows.get(rule)?;
                        hits.push(rule as u32);
                    }
                    if node.looped {
                        ends.push(hits.len());
                    }
                }
                let retained = match &payload {
                    Payload::List(rows) | Payload::Record(rows) => rows.cells.len(),
                    Payload::Unchanged => 0,
                    Payload::Edits { sets, .. } => sets.len(),
                };
                Census::domain("trace table cells captured", retained, size_of::<Cell>());
                Census::domain("trace table hits captured", hits.len(), size_of::<u32>());
                Census::domain("trace table item offsets", ends.len(), size_of::<usize>());
                Some(Self::Table {
                    payload,
                    hits,
                    ends,
                })
            }
            Kind::Expression if node.column_expression(request.is_some()) => {
                if event.facts.is_empty() || (!node.looped && event.facts.len() != 1) {
                    return None;
                }
                let wrapped = node.wrapped_patch();
                let mut published = false;
                let mut columns: Vec<_> = node
                    .exprs
                    .iter()
                    .map(|_| Vec::with_capacity(event.facts.len()))
                    .collect();
                for fact in event.facts.iter() {
                    if fact.skipped || fact.children.is_some() || fact.host.is_some() {
                        return None;
                    }
                    if wrapped {
                        // An absent head installs the entire subtree, even
                        // its explicit nulls. Never apply the unwrapped
                        // object proof to a rejected wrapper.
                        if !fact.values.appended(
                            request?.source,
                            &event.output,
                            &event.input,
                            node.physical.as_deref()?,
                            &node.exprs,
                        ) {
                            return None;
                        }
                        published = true;
                    }
                    let mut cells = fact.values.observed(reader);
                    for (index, column) in columns.iter_mut().enumerate() {
                        let mut v = cells.next()?;
                        if node.pass {
                            if let Variable::Dynamic(date) = &v {
                                if !wrapped || !fact.values.native_date(index) {
                                    return None;
                                }
                                v = Variable::from(date.to_value());
                            }
                            // A null requires an edit against input. Bound
                            // every object in the added tree below the size
                            // where the writer can choose a source reference.
                            match v {
                                Variable::Number(_) | Variable::String(_) | Variable::Bool(_) => {}
                                Variable::Null if wrapped && node.exprs.len() < REFERENCE_FROM => {}
                                _ => return None,
                            }
                        } else if !plain_literal(&v) {
                            return None;
                        }
                        column.push(v);
                    }
                    if cells.next().is_some() {
                        return None;
                    }
                    // The non-null results above can only overwrite scalar
                    // leaves. Require the actual patch of the same frozen
                    // receiver, with no committed collision or later edit.
                    if !node.receiver_keys.is_empty() {
                        published = request.is_some_and(|r| {
                            r.source
                                .scalar_receivers(r.row, &event.input, &node.receiver_keys)
                        }) && fact.values.published(
                            &event.output,
                            &event.input,
                            &node.exprs,
                            true,
                        );
                    }
                }
                let items = if node.looped {
                    let input = input(reader);
                    let (list, row) = list_field(node, event, input.as_ref())?;
                    verify_items(node, list, row, &columns, input.as_ref())?
                } else if published {
                    Census::domain("trace published patch fields", columns.len(), 0);
                    false
                } else if let Some(input) = input(reader) {
                    let output = reader.get(&event.output);
                    let mut patch = Patch::new(node, &columns, 0);
                    patch.object(&input, &output)?;
                    Census::domain("trace verified patch fields", columns.len(), 0);
                    false
                } else {
                    let (fields, row, prefix, overlay) = event.output.publication(&event.input)?;
                    let path = node.physical.as_deref().unwrap_or_default();
                    if overlay || prefix.is_some_and(|p| p != path) || fields.len() != columns.len()
                    {
                        return None;
                    }
                    for (((key, value), (_, name)), column) in
                        fields.iter().zip(&node.exprs).zip(&columns)
                    {
                        let local = if prefix.is_some() || path.is_empty() {
                            key.as_ref()
                        } else {
                            DotPath::tail(key, path)?
                        };
                        if local != name.as_ref()
                            || !value.present_at(row)
                            || !native::stable_equal(&column[0], &value.materialize(row))
                        {
                            return None;
                        }
                    }
                    false
                };
                Census::domain(
                    "trace projected results",
                    event.facts.len() * columns.len(),
                    0,
                );
                let encode = || {
                    let text = RowWriter::new(template).projected_results(node, &columns, items);
                    Census::domain("trace projected result bytes", text.len(), 1);
                    text
                };
                let fragment = match state.reuse {
                    Some(reuse) => reuse.fragment(event.site, &columns, items, encode),
                    None => Fragment::Local(encode()),
                };
                Some(Self::Results(fragment))
            }
            _ => None,
        }
    }
}

// No host-defined conversion and no candidate for a source reference
// anywhere in this literal. A child may render under a different request.
fn plain_literal(value: &Variable) -> bool {
    !crate::compiled::exact::any_nested(value, |v| match v {
        Variable::Array(a) => a.borrow().len() >= REFERENCE_FROM,
        Variable::Object(o) => o.borrow().len() >= REFERENCE_FROM,
        Variable::Dynamic(_) => true,
        _ => false,
    })
}

#[test]
fn literal_eligibility_follows_current_nested_size_and_dynamic_content() {
    let item = Variable::from_array(vec![Variable::Null; REFERENCE_FROM - 1]);
    let root = Variable::from_array(vec![item.clone(), item.clone()]);
    assert!(plain_literal(&root));
    let items = item.as_array().unwrap();
    items.borrow_mut().push(Variable::Null);
    assert!(!plain_literal(&root));
    let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
    *items.borrow_mut() = vec![date];
    assert!(!plain_literal(&root));
    items.borrow_mut().clear();
    assert!(plain_literal(&root));
}

// Prove V1's input+results union against the live members of the
// publication. Only disjoint non-null scalar writes reach this point.
// An inherited null is still a member, whereas a missing field is not.
struct Patch<'s> {
    node: &'s NodeT,
    columns: &'s [Vec<Variable>],
    item: usize,
    written: usize,
    inherited: usize,
}

impl<'s> Patch<'s> {
    fn new(node: &'s NodeT, columns: &'s [Vec<Variable>], item: usize) -> Self {
        Self {
            node,
            columns,
            item,
            written: 0,
            inherited: 0,
        }
    }

    fn member(
        &mut self,
        name: &str,
        slot: Option<usize>,
        old: Option<&Members<'_>>,
        actual: &Variable,
    ) -> Option<()> {
        let before = old.and_then(|m| m.get(name));
        self.inherited += usize::from(before.is_some());
        if let Some(i) = slot {
            if !self.node.plain_results && !DotPath::plain(name) {
                return None;
            }
            self.written += 1;
            return native::stable_equal(&self.columns[i][self.item], actual).then_some(());
        }
        let before = before?;
        if !self.node.plain_results && matches!(actual, Variable::Object(_)) {
            // A literal key containing a dot cannot stand for a path.
            if !DotPath::plain(name) {
                return None;
            }
            let writes = self.node.result_children(name);
            if !writes.is_empty() {
                // An existing object with scalar member updates. Check
                // both key sets, including unmodified siblings. Deeper
                // or overlapping writes retain the ordinary pricer.
                let (Variable::Object(a), Variable::Object(b)) = (before, actual) else {
                    return None;
                };
                let (a, b) = (a.borrow(), b.borrow());
                let members = Members::bind(&a)?;
                Members::bind(&b)?;
                let mut kept = 0;
                for (key, value) in b.iter() {
                    let prior = members.get(key);
                    kept += usize::from(prior.is_some());
                    let expected = match writes.binary_search_by(|k| {
                        self.node.exprs[k.ordinal].1[name.len() + 1..].cmp(key.as_str())
                    }) {
                        Ok(i) if DotPath::plain(key.as_str()) => {
                            self.written += 1;
                            &self.columns[writes[i].ordinal][self.item]
                        }
                        _ => prior?,
                    };
                    if !native::stable_equal(expected, value) {
                        return None;
                    }
                }
                return (kept == members.len()).then_some(());
            }
        }
        native::stable_equal(before, actual).then_some(())
    }

    fn complete(&self, old: Option<&Members<'_>>) -> Option<()> {
        (self.written == self.columns.len() && self.inherited == old.map_or(0, Members::len))
            .then_some(())
    }

    fn object(&mut self, before: &Variable, after: &Variable) -> Option<()> {
        let (Variable::Object(a), Variable::Object(b)) = (before, after) else {
            return None;
        };
        let (a, b) = (a.borrow(), b.borrow());
        let old = Members::bind(&a)?;
        Members::bind(&b)?;
        for (key, actual) in b.iter() {
            let name = key.as_str();
            self.member(name, self.node.result_slot(name), Some(&old), actual)?;
        }
        self.complete(Some(&old))
    }
}

fn verify_items(
    node: &NodeT,
    list: &Leaf<'_>,
    row: usize,
    columns: &[Vec<Variable>],
    input: Option<&Variable>,
) -> Option<bool> {
    let items = if node.pass {
        let Variable::Array(items) = node.selected(input?)? else {
            return None;
        };
        if items.borrow().len() != columns[0].len() {
            return None;
        }
        Some(items)
    } else {
        None
    };
    let records = match list {
        Leaf::Records(records) => records,
        Leaf::List(list) if !list.has_lent_cells() => {
            let items = items.as_ref()?.borrow();
            let (start, end) = list.range(row)?;
            if end - start != items.len() {
                return None;
            }
            for (j, item) in items.iter().enumerate() {
                let output = list.child.materialize(start + j);
                Patch::new(node, columns, j).object(item, &output)?;
            }
            Census::domain("trace verified list items", items.len(), 0);
            return Some(true);
        }
        _ => return None,
    };
    let (start, end) = records.range(row)?;
    if end - start != columns[0].len()
        || records
            .nulls()
            .is_some_and(|bits| (start..end).any(|i| Bits::get(&bits, i)))
    {
        return None;
    }
    let Some(items) = items else {
        let fields = records.ordered_fields();
        if fields.len() != columns.len() {
            return None;
        }
        for (((name, leaf, mask), (_, key)), column) in fields.iter().zip(&node.exprs).zip(columns)
        {
            if name.as_str() != key.as_ref()
                || (start..end).zip(column).any(|(i, v)| {
                    !Bits::get(mask, i) || !native::stable_equal(v, &leaf.materialize(i))
                })
            {
                return None;
            }
        }
        return Some(false);
    };

    if !records.plain_fields() {
        return None;
    }
    let fields = records.fields();
    let orders = if std::ptr::eq(fields, records.ordered_fields()) {
        Vec::new()
    } else {
        Shape::policy(records)?.orders(records, start, end)?
    };
    let slots: Vec<_> = fields
        .iter()
        .map(|(name, ..)| node.result_slot(name.as_str()))
        .collect();
    let mut objects = false;
    let items = items.borrow();
    for (j, item) in items.iter().enumerate() {
        let old = match item {
            Variable::Object(o) => Some(o.borrow()),
            Variable::Dynamic(_) => return None,
            _ => None,
        };
        let old = match old.as_deref() {
            Some(map) => Some(Members::bind(map)?),
            None => None,
        };
        objects |= old.is_some();
        let mut patch = Patch::new(node, columns, j);
        for (field, ((key, leaf, mask), slot)) in fields.iter().zip(&slots).enumerate() {
            let live = Bits::get(mask, start + j);
            if orders.get(j).is_some_and(|o| o.contains(field) != live) {
                return None;
            }
            if live {
                patch.member(key, *slot, old.as_ref(), &leaf.materialize(start + j))?;
            }
        }
        patch.complete(old.as_ref())?;
    }
    Census::domain("trace verified record items", items.len(), 0);
    Some(objects)
}

#[test]
fn dotted_proof_requires_the_exact_receiver_and_each_written_leaf_once() {
    use serde_json::json;
    let source = json!({"type":"expressionNode","id":"set","name":"set","content":{
        "passThrough":true,"expressions":[
            {"id":"n","key":"n","value":"1"},
            {"id":"v","key":"o.k","value":"2"}
        ]
    }});
    let template = Template::new([Some(Arc::new(serde_json::from_value(source).unwrap()))]);
    let node = template.node(0).unwrap();
    let columns = [
        vec![Variable::from(json!(1))],
        vec![Variable::from(json!(2))],
    ];
    let old: Variable = json!({"o":{"k":0,"keep":null}}).into();
    let good: Variable = json!({"o":{"k":2,"keep":null},"n":1}).into();
    assert!(Patch::new(node, &columns, 0).object(&old, &good).is_some());
    for wrong in [
        json!({"o":{"k":2},"n":1}),
        json!({"o":{"k":2,"keep":false},"n":1}),
        json!({"o":{"k":0,"keep":null},"n":1,"o.k":2}),
        json!({"o":{"k":2,"keep":null},"o.k":2}),
        json!({"o":{"k":2,"keep":null},"n":null}),
    ] {
        let after = Variable::from(wrong.clone());
        assert!(
            Patch::new(node, &columns, 0).object(&old, &after).is_none(),
            "{wrong}"
        );
    }
}
