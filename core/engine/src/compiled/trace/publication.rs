//! A successful, inherited transition can publish its frozen fields directly.
//! Only the matched columns cross into the wire writer. In particular a table
//! row is a tuple of cells, not one object per segment per iteration.
use super::collect::{NodeT, Template};
use super::core::{self, Packing};
use super::native::{self, Kind};
use super::rows::{RowWriter, REFERENCE_FROM};
use super::shape::{ordinal, Order, Pattern, Shape, TablePlan};
use super::value::{self, FastMap, Obj, Val};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Leaf, Records};
use crate::compiled::runtime::{Event, Reader};
use rust_decimal::Decimal;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(super) enum Publication {
    Results(String),
    Table {
        payload: Payload,
        hits: Vec<u32>,
        ends: Vec<usize>,
    },
}

pub(super) enum Payload {
    Record(Rows),
    List(Rows),
}

enum Cell {
    Missing,
    Null,
    Bool(bool),
    Number(Decimal),
    Text(Box<str>),
}

impl Cell {
    fn capture(value: Variable) -> Option<Self> {
        Some(match value {
            Variable::Null => Self::Null,
            Variable::Bool(v) => Self::Bool(v),
            Variable::Number(v) => Self::Number(v),
            Variable::String(v) => Self::Text(v.as_str().into()),
            _ => return None,
        })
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

pub(super) struct Rows {
    shape: Arc<Shape>,
    cells: Vec<Cell>,
    nulls: Vec<bool>,
    orders: Vec<Order>,
    groups: Option<Vec<Range<usize>>>,
}

impl Rows {
    fn new(shape: Arc<Shape>, len: usize) -> Self {
        Self {
            cells: Vec::with_capacity(len * shape.heads.len()),
            shape,
            nulls: Vec::with_capacity(len),
            orders: Vec::new(),
            groups: None,
        }
    }

    fn list(plan: &TablePlan, list: &Leaf<'_>, row: usize) -> Option<Self> {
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
                    // Independently packable inner arrays must be priced
                    // and compared *after* their own compression.
                    if lo != end || hi - lo >= core::PACK_MIN {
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
        let shape = plan.bind(None, fields.iter().map(|(path, ..)| path.as_str()))?;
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
                    Cell::capture(leaf.materialize(i))?
                } else {
                    Cell::Missing
                });
            }
        }
        Some(rows)
    }

    // A root or one immediate child of a source may be referenced. A
    // different first live member disproves equality without constructing
    // the output. A possible match stays with the exact reference selector.
    fn may_reference(&self, source: &Variable) -> bool {
        let count = self.groups.as_ref().map_or(self.nulls.len(), Vec::len);
        if count < REFERENCE_FROM {
            return false;
        }
        let possible = |candidate: &Variable| {
            let Variable::Array(items) = candidate else {
                return matches!(candidate, Variable::Dynamic(_));
            };
            let items = items.borrow();
            if items.len() != count {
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
            self.shape
                .heads
                .iter()
                .zip(&self.cells)
                .all(|(head, cell)| matches!(cell, Cell::Missing) || first.contains_key_str(head))
        };
        possible(source)
            || matches!(source, Variable::Object(o) if o.borrow().iter().any(|(_, v)| possible(v)))
    }

    pub(super) fn write(&self, list: bool, out: &mut String) {
        let width = self.shape.heads.len();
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
            static KEYS: [Rc<str>; REFERENCE_FROM - 1] = std::array::from_fn(|i| Rc::from(ordinal(i)));
        }
        let items: Vec<_> = if scalar {
            self.cells.iter().map(Cell::value).collect()
        } else {
            let regroup = self.shape.interleaved || !self.orders.is_empty();
            KEYS.with(|keys| {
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
                        let order = self.orders.get(row).copied().unwrap_or_else(|| {
                            let mut order = Order::default();
                            for (i, cell) in fields.iter().enumerate() {
                                if !matches!(cell, Cell::Missing) {
                                    order.insert(i);
                                }
                            }
                            order
                        });
                        for i in self.shape.plan(order, &mut shapes.sparse).fields() {
                            obj.push_unique(keys[i].clone(), fields[i].value());
                        }
                        Val::obj(obj)
                    })
                    .collect()
            })
        };
        Census::domain("trace encoded table tuples", items.len(), 0);
        let items = if let Some(groups) = &self.groups {
            groups
                .iter()
                .map(|r| Val::arr(items[r.clone()].to_vec()))
                .collect()
        } else {
            items
        };
        if !list {
            shapes.write(&items[0], out);
            return;
        }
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
                order.insert((key.as_bytes()[0] - b'a') as usize);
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

// Select a list from the *published* snapshot. For a pass-through the new
// root must be absent from the input and every inherited field unchanged.
// In-place lists and existing output ancestors need the normal edit pricer.
fn list_field<'s, 'a>(
    node: &NodeT,
    event: &'s Event<'a>,
    input: Option<&Variable>,
) -> Option<(&'s Leaf<'a>, usize)> {
    let (fields, row, prefix, overlay) = event.output.publication(&event.input)?;
    let physical = node.physical.as_deref().unwrap_or_default();
    if prefix.is_some_and(|p| p != physical || overlay != node.pass) || overlay && !node.pass {
        return None;
    }
    let key = if prefix.is_some() { "" } else { physical };
    if node.pass {
        let Variable::Object(old) = input? else {
            return None;
        };
        let old = old.borrow();
        if old.contains_key_str(node.at.as_deref()?.first()?) {
            return None;
        }
        if !overlay {
            let mut kept = 0;
            for (slot, (name, value)) in fields.iter().enumerate() {
                if name.as_ref() == key || !value.present_at(row) {
                    continue;
                }
                if !DotPath::plain(name)
                    || fields[..slot].iter().any(|(key, _)| key == name)
                    || !old
                        .get_str(name)
                        .is_some_and(|v| native::stable_equal(v, &value.materialize(row)))
                {
                    return None;
                }
                kept += 1;
            }
            if kept != old.len() {
                return None;
            }
        }
    }
    if (overlay || !node.pass) && fields.len() != 1 {
        return None;
    }
    let mut matched = fields.iter().filter(|(k, _)| k.as_ref() == key);
    let (_, list) = matched.next()?;
    if matched.next().is_some() || !list.present_at(row) {
        return None;
    }
    list.origin(row)
}

impl Publication {
    pub fn project(
        template: &Template,
        node: &NodeT,
        event: &Event<'_>,
        previous: &Event<'_>,
        reader: &mut Reader,
        request: Option<&Variable>,
    ) -> Option<Self> {
        if event
            .facts
            .iter()
            .any(|f| f.skipped || !f.children.is_empty() || f.host.is_some())
        {
            return None;
        }
        let input = node.pass.then(|| reader.get(&event.input));
        match node.kind {
            Kind::Table => {
                // Direct tables only. Nested rows may prefer an alternative
                // source or an edit to the caller's input, even on success.
                let request = request?;
                let plan = node.table.as_deref()?;
                let payload = if node.looped || node.multiple {
                    let (list, row) = list_field(node, event, input.as_ref())?;
                    let rows = Rows::list(plan, list, row)?;
                    if rows.groups.as_ref().map_or(rows.nulls.len(), Vec::len) >= REFERENCE_FROM
                        && (rows.may_reference(request)
                            || rows.may_reference(&reader.get(&previous.output)))
                    {
                        return None;
                    }
                    Payload::List(rows)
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
                            Cell::capture(leaf.materialize(row))?
                        } else {
                            Cell::Missing
                        });
                    }
                    Payload::Record(rows)
                };
                let mut hits = Vec::with_capacity(event.facts.len());
                let mut ends = Vec::new();
                if node.looped {
                    ends.reserve(event.facts.len());
                }
                for fact in &event.facts {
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
                let rows = match &payload {
                    Payload::List(rows) | Payload::Record(rows) => rows,
                };
                Census::domain(
                    "trace table cells captured",
                    rows.cells.len(),
                    size_of::<Cell>(),
                );
                Census::domain("trace table hits captured", hits.len(), size_of::<u32>());
                Census::domain("trace table item offsets", ends.len(), size_of::<usize>());
                Some(Self::Table {
                    payload,
                    hits,
                    ends,
                })
            }
            Kind::Expression
                if node.independent && (!node.pass || node.looped && request.is_some()) =>
            {
                if event.facts.is_empty() || (!node.looped && event.facts.len() != 1) {
                    return None;
                }
                let mut columns: Vec<_> = node
                    .exprs
                    .iter()
                    .map(|_| Vec::with_capacity(event.facts.len()))
                    .collect();
                for fact in &event.facts {
                    let mut cells = fact.values.iter();
                    for column in &mut columns {
                        let v = cells.next()?;
                        if !plain_literal(&v) {
                            return None;
                        }
                        column.push(v);
                    }
                    if cells.next().is_some() {
                        return None;
                    }
                }
                let items = if node.looped {
                    let (Leaf::Records(records), row) = list_field(node, event, input.as_ref())?
                    else {
                        return None;
                    };
                    verify_items(node, records, row, &columns, input.as_ref())?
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
                let mut writer = RowWriter::new(template);
                Census::domain(
                    "trace projected results",
                    event.facts.len() * columns.len(),
                    0,
                );
                let text = writer.projected_results(node, &columns, items);
                Census::domain("trace projected result bytes", text.len(), 1);
                Some(Self::Results(text))
            }
            _ => None,
        }
    }
}

// No host-defined conversion and no candidate for a source reference
// anywhere in this literal. A child may render under a different request.
fn plain_literal(value: &Variable) -> bool {
    match value {
        Variable::Array(_) | Variable::Object(_) => {
            !crate::compiled::exact::any_nested(value, |v| match v {
                Variable::Array(a) => a.borrow().len() >= REFERENCE_FROM,
                Variable::Object(o) => o.borrow().len() >= REFERENCE_FROM,
                Variable::Dynamic(_) => true,
                _ => false,
            })
        }
        Variable::Dynamic(_) => false,
        _ => true,
    }
}

fn verify_items(
    node: &NodeT,
    records: &Records<'_>,
    row: usize,
    columns: &[Vec<Variable>],
    input: Option<&Variable>,
) -> Option<bool> {
    let (start, end) = records.range(row)?;
    let fields = records.ordered_fields();
    if end - start != columns[0].len()
        || records
            .nulls()
            .is_some_and(|bits| (start..end).any(|i| Bits::get(&bits, i)))
    {
        return None;
    }
    if !node.pass {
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
    }

    // For a union of plain scalar results and the original item fields,
    // compare each actual member. Scalar items have no inherited members.
    if !node.plain_results
        || columns.iter().flatten().any(|v| {
            !matches!(
                v,
                Variable::Number(_) | Variable::String(_) | Variable::Bool(_)
            )
        })
        || !records.plain_fields()
        || fields.len() != records.fields().len()
    {
        return None;
    }
    let Variable::Array(items) = node.selected(input?)? else {
        return None;
    };
    let items = items.borrow();
    if items.len() != end - start {
        return None;
    }
    let slots: Vec<_> = fields
        .iter()
        .map(|(name, ..)| {
            node.order
                .binary_search_by(|k| node.exprs[k.ordinal].1.as_ref().cmp(name.as_str()))
                .ok()
                .map(|i| node.order[i].ordinal)
        })
        .collect();
    let mut objects = false;
    for (j, item) in items.iter().enumerate() {
        let old = match item {
            Variable::Object(o) => Some(o.borrow()),
            _ => None,
        };
        objects |= old.is_some();
        let mut writes = 0;
        let mut inherited = 0;
        for ((key, leaf, mask), slot) in fields.iter().zip(&slots) {
            if !Bits::get(mask, start + j) {
                continue;
            }
            let before = old.as_ref().and_then(|m| m.get(key));
            let expected = if let Some(at) = slot {
                writes += 1;
                inherited += usize::from(before.is_some());
                &columns[*at][j]
            } else {
                inherited += 1;
                before?
            };
            if !native::stable_equal(expected, &leaf.materialize(start + j)) {
                return None;
            }
        }
        if writes != columns.len() || inherited != old.as_ref().map_or(0, |m| m.len()) {
            return None;
        }
    }
    Some(objects)
}
