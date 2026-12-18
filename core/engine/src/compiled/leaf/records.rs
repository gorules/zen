use super::{Bits, Dict, Leaf, Store};
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;
use zen_types::variable::VariableMap;

pub(crate) type Field<'a> = (Symbol, Leaf<'a>, Rc<[u64]>);

pub(crate) struct Listing<'c> {
    pub fields: Vec<(&'c str, &'c [u64], Column<'c>, u8)>,
    pub nulled: Option<&'c [u64]>,
}
type Lanes = (Vec<Vec<u64>>, Option<Vec<u64>>, bool);

// Trace encoding must distinguish lists that may have escaped during
// execution from those first materialized for the completed response.
// Only the former can have acquired aliases in the evaluation.
#[derive(Debug)]
enum Materialized {
    Shared(Rc<[Variable]>),
    Response(Rc<[Variable]>),
}

#[derive(Debug)]
pub(crate) struct Records<'a> {
    pub(super) rows: usize,
    pub(super) offsets: Vec<i32>,
    pub(super) valid: Vec<u64>,
    pub(super) fields: Vec<Field<'a>>,
    // A sparse patch can place the same key at different positions.
    // Reads use fields, with one binding per key. Writers visit the
    // ordered slots, sharing the values but with disjoint presence masks.
    order: Option<Rc<[Field<'a>]>>,
    pub(super) nulled: Option<Rc<[u64]>>,
    // Nested records keep their path columns until a row consumer needs
    // objects. Their paths are not literal struct field names.
    pub(crate) layout: Option<Rc<super::Nested>>,
    dense: OnceCell<Materialized>,
    lanes: OnceCell<Lanes>,
    maker: OnceCell<Option<Maker>>,
    labels: OnceCell<Option<Vec<Box<str>>>>,
    names: OnceCell<Vec<Box<str>>>,
}

#[derive(Debug)]
pub(crate) struct Maker {
    uniform: Option<Rc<zen_types::variable::Shape>>,
    shapes: std::cell::RefCell<Vec<(u64, Option<Rc<zen_types::variable::Shape>>)>>,
    cached: Vec<Option<Decoded>>,
}

type Decoded = (Rc<[i32]>, Vec<Variable>);

impl<'a> Records<'a> {
    pub const LANE_VIEW: bool = true;

    // Rebase list offsets at tile boundaries. The flat payloads still
    // belong to the individual tiles and use one shared child index.
    pub fn concatenate(leaves: &[Leaf<'a>], rows: &Rc<[(usize, usize)]>) -> Option<Leaf<'a>> {
        let parts = leaves
            .iter()
            .map(|leaf| match leaf {
                Leaf::Records(part) if part.layout.is_none() => Some(part.as_ref()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let first = parts.first()?;
        if !parts.iter().all(|part| {
            part.fields
                .iter()
                .map(|f| &f.0)
                .eq(first.fields.iter().map(|f| &f.0))
        }) {
            return None;
        }
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        offsets.push(0i32);
        for part in &parts {
            let base = *offsets.last()?;
            for &offset in &part.offsets[1..] {
                offsets.push(base.checked_add(offset)?);
            }
        }
        let valid = Bits::of(rows.len(), |i| {
            let (part, at) = rows[i];
            parts[part].valid(at)
        });
        let items: Rc<[(usize, usize)]> = parts
            .iter()
            .enumerate()
            .flat_map(|(n, part)| (0..part.count()).map(move |i| (n, i)))
            .collect();
        let mask = |f: &dyn Fn(&Self, usize) -> bool| -> Rc<[u64]> {
            Bits::of(items.len(), |i| {
                let (part, at) = items[i];
                f(parts[part], at)
            })
            .into()
        };
        let nulled = parts
            .iter()
            .any(|p| p.nulled.is_some())
            .then(|| mask(&|p, i| p.nulled.as_ref().is_some_and(|bits| Bits::get(bits, i))));
        let fields: Vec<Field<'a>> = first
            .fields
            .iter()
            .enumerate()
            .map(|(index, (name, _, _))| {
                let leaves = parts.iter().map(|p| p.fields[index].1.clone()).collect();
                let present = mask(&|p, i| Bits::get(&p.fields[index].2, i));
                (name.clone(), Leaf::stitched(leaves, items.clone()), present)
            })
            .collect();
        let mut output = Self::new(rows.len(), offsets, valid, fields, nulled);
        if parts.iter().any(|part| part.order.is_some()) {
            // Embed each tile's slots in the same sequence. A tile can
            // skip slots introduced by an insertion in a different tile.
            let mut slots: Vec<Field<'a>> = Vec::new();
            let mut base = 0;
            for part in &parts {
                let mut next = 0;
                for (name, _, mask) in part.ordered_fields() {
                    let index = match slots[next..].iter().position(|f| &f.0 == name) {
                        Some(at) => next + at,
                        None => {
                            let (_, values, _) = output.fields.iter().find(|f| &f.0 == name)?;
                            let bits = vec![0u64; items.len().div_ceil(64)];
                            slots.push((name.clone(), values.clone(), bits.into()));
                            slots.len() - 1
                        }
                    };
                    let present = Rc::make_mut(&mut slots[index].2);
                    Bits::splice(present, base, mask, part.count());
                    next = index + 1;
                }
                base += part.count();
            }
            output.order = Some(slots.into());
        }
        Some(Leaf::Records(Rc::new(output)))
    }

    // A patch updates an existing field in place but appends a missing
    // field. One shared field order works only if no later field is
    // already present on a row where the patch would insert this key.
    fn patch_order(fields: &[Field<'a>], index: usize, patch: &[u64]) -> bool {
        let later = &fields[index + 1..];
        later.is_empty()
            || fields[index]
                .2
                .iter()
                .zip(patch)
                .enumerate()
                .all(|(word, (&old, &new))| {
                    let added = new & !old;
                    added == 0 || later.iter().all(|(_, _, bits)| bits[word] & added == 0)
                })
    }

    // Call before replacing a logical field. Deletions clear its old
    // slots, updates retain their position and new keys go at the end.
    pub fn update_order(
        order: &mut Option<Vec<Field<'a>>>,
        fields: &[Field<'a>],
        index: usize,
        updated: &Field<'a>,
    ) {
        let Some((_, _, old)) = fields.get(index) else {
            if let Some(slots) = order {
                slots.push(updated.clone());
            }
            return;
        };
        let (name, values, present) = updated;
        if order.is_none() && Self::patch_order(fields, index, present) {
            return;
        }
        let slots = order.get_or_insert_with(|| fields.to_vec());
        for slot in slots.iter_mut().filter(|f| &f.0 == name) {
            slot.1 = values.clone();
            if slot.2.iter().zip(present.iter()).any(|(a, b)| a & !b != 0) {
                Bits::and(Rc::make_mut(&mut slot.2), present);
            }
        }
        let added: Vec<u64> = present
            .iter()
            .zip(old.iter())
            .map(|(a, b)| a & !b)
            .collect();
        if !Bits::none(&added) {
            slots.push((name.clone(), values.clone(), added.into()));
        }
    }

    pub fn with_order(mut self, order: Option<Vec<Field<'a>>>) -> Self {
        self.order = order.map(Rc::from);
        self
    }

    pub fn ordered_fields(&self) -> &[Field<'a>] {
        self.order.as_deref().unwrap_or(&self.fields)
    }

    pub fn selected_order(
        &self,
        fields: &[Field<'a>],
        picks: Option<&[usize]>,
    ) -> Option<Vec<Field<'a>>> {
        let order = self.order.as_deref()?;
        let Some(picks) = picks else {
            return Some(order.to_vec());
        };
        Some(
            order
                .iter()
                .map(|(name, _, mask)| {
                    let field = fields.iter().find(|f| &f.0 == name).expect("ordered field");
                    (
                        name.clone(),
                        field.1.clone(),
                        Bits::gather(mask, picks).into(),
                    )
                })
                .collect(),
        )
    }

    pub(super) fn masked(&self, valid: Vec<u64>) -> Self {
        Self {
            order: self.order.clone(),
            layout: self.layout.clone(),
            ..Self::new(
                self.rows,
                self.offsets.clone(),
                valid,
                self.fields.clone(),
                self.nulled.clone(),
            )
        }
    }

    pub fn spread(&self, positions: &[usize], rows: usize) -> Option<Records<'a>> {
        if positions.len() != self.rows
            || positions.windows(2).any(|w| w[0] >= w[1])
            || positions.last().is_some_and(|&last| last >= rows)
        {
            return None;
        }
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut valid = vec![0u64; rows.div_ceil(64)];
        offsets.push(0i32);
        for (at, &row) in positions.iter().enumerate() {
            let start = *self.offsets.get(at)?;
            offsets.resize(row + 1, start);
            offsets.push(*self.offsets.get(at + 1)?);
            Bits::set(&mut valid, row, Bits::get(&self.valid, at));
        }
        let end = self.offsets.last().copied().unwrap_or(0);
        offsets.resize(rows + 1, end);
        Some(Records {
            layout: self.layout.clone(),
            order: self.order.clone(),
            ..Records::new(
                rows,
                offsets,
                valid,
                self.fields.clone(),
                self.nulled.clone(),
            )
        })
    }

    pub fn pick(&self, positions: &[usize]) -> Records<'a> {
        let rows = positions.len();
        let mut offsets = Vec::with_capacity(rows + 1);
        let mut valid = vec![0u64; rows.div_ceil(64)];
        let mut items: Vec<usize> = Vec::new();
        offsets.push(0i32);
        for (at, &row) in positions.iter().enumerate() {
            if let Some((start, end)) = self.range(row) {
                Bits::set(&mut valid, at, true);
                items.extend(start..end);
            }
            offsets.push(i32::try_from(items.len()).unwrap_or(i32::MAX));
        }
        let items: Rc<[usize]> = items.into();
        let fields: Vec<_> = self
            .fields
            .iter()
            .map(|(key, leaf, present)| {
                (
                    key.clone(),
                    leaf.pick(&items),
                    Rc::from(Bits::gather(present, &items)),
                )
            })
            .collect();
        let nulled = self
            .nulled
            .as_ref()
            .map(|nulled| Rc::from(Bits::gather(nulled, &items)));
        Records {
            layout: self.layout.clone(),
            order: self.selected_order(&fields, Some(&items)).map(Rc::from),
            ..Records::new(rows, offsets, valid, fields, nulled)
        }
    }

    pub fn unexposed(&self) -> bool {
        !matches!(self.dense.get(), Some(Materialized::Shared(_)))
    }

    pub fn id(&self) -> usize {
        self as *const Self as usize
    }

    pub fn listing(&self) -> Option<Listing<'_>> {
        let ordered = self.ordered_fields();
        if ordered.len() >= 8 && !self.unexposed() || ordered.len() > 32 {
            return None;
        }
        let fields = ordered
            .iter()
            .map(|(key, leaf, present)| {
                let key = key.as_str();
                // A validated one-column layout may be encoded as nested
                // records. A dot in a flat field is still a literal dot.
                let nested = self.layout.is_some() && self.fields.len() == 1;
                if key.starts_with('$') || (!nested && !DotPath::plain(key)) {
                    return None;
                }
                let (column, kind) = leaf.plain()?;
                Some((key, &**present, column, kind))
            })
            .collect::<Option<_>>()?;
        Some(Listing {
            fields,
            nulled: self.nulled.as_deref(),
        })
    }

    pub(super) fn labels(&self) -> Option<&[Box<str>]> {
        self.labels
            .get_or_init(|| {
                self.ordered_fields()
                    .iter()
                    .map(|(key, _, _)| {
                        DotPath::plain(key.as_str()).then(|| {
                            let mut text = serde_json::to_string(key.as_str()).unwrap_or_default();
                            text.push(':');
                            text.into_boxed_str()
                        })
                    })
                    .collect()
            })
            .as_deref()
    }

    pub fn new(
        rows: usize,
        offsets: Vec<i32>,
        valid: Vec<u64>,
        fields: Vec<Field<'a>>,
        nulled: Option<Rc<[u64]>>,
    ) -> Records<'a> {
        Records {
            rows,
            offsets,
            valid,
            fields,
            order: None,
            nulled,
            layout: None,
            dense: OnceCell::new(),
            lanes: OnceCell::new(),
            maker: OnceCell::new(),
            labels: OnceCell::new(),
            names: OnceCell::new(),
        }
    }

    pub fn names(&self) -> &[Box<str>] {
        self.names.get_or_init(|| {
            self.fields
                .iter()
                .map(|(key, _, _)| DotPath::unescape(key.as_str()).into())
                .collect()
        })
    }

    fn item_shape(fields: &[Field<'a>], pattern: u64) -> Option<Rc<zen_types::variable::Shape>> {
        let mut map = VariableMap::with_capacity(fields.len());
        for (at, (key, _, _)) in fields.iter().enumerate() {
            if pattern >> at & 1 == 1 {
                map.insert(key.clone(), Variable::Null);
            }
        }
        map.shape()
            .filter(|_| map.len() == pattern.count_ones() as usize)
            .cloned()
    }

    fn maker(&self) -> Option<&Maker> {
        self.maker
            .get_or_init(|| {
                let fields = self.ordered_fields();
                if self.nulled.is_some()
                    || fields.len() > 64
                    || fields
                        .iter()
                        .any(|(key, _, _)| !DotPath::plain(key.as_str()))
                {
                    return None;
                }
                let cached = fields
                    .iter()
                    .map(|(_, leaf, _)| match leaf {
                        Leaf::Typed(array) => match (&array.values, &array.valid) {
                            (Store::Coded { codes, dict }, None)
                                if !matches!(**dict, Dict::Any(_)) =>
                            {
                                let values = dict.dictionary();
                                Some((
                                    codes.clone(),
                                    (0..values.len())
                                        .map(|code| values.variable(code))
                                        .collect(),
                                ))
                            }
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                // A dense record list has one map shape for every item.
                // Prove it once over the bitmaps instead of rebuilding the
                // presence pattern and searching the shape cache per item.
                let uniform = if fields
                    .iter()
                    .all(|(_, _, bits)| Bits::full(bits, 0, self.count()))
                {
                    let pattern = 1u64
                        .checked_shl(fields.len() as u32)
                        .unwrap_or(0)
                        .wrapping_sub(1);
                    Self::item_shape(fields, pattern)
                } else {
                    None
                };
                Some(Maker {
                    uniform,
                    shapes: std::cell::RefCell::new(Vec::new()),
                    cached,
                })
            })
            .as_ref()
    }

    fn made(&self, maker: &Maker, item: usize) -> Variable {
        let value = |(at, (_, leaf, _)): (usize, &Field<'a>)| match maker
            .cached
            .get(at)
            .and_then(Option::as_ref)
        {
            Some((codes, values)) => codes
                .get(item)
                .and_then(|&code| usize::try_from(code).ok())
                .and_then(|code| values.get(code))
                .cloned()
                .unwrap_or(Variable::Null),
            None => leaf.get(item),
        };
        let fields = self.ordered_fields();
        if let Some(shape) = &maker.uniform {
            return Variable::from_object(VariableMap::from_shape(
                shape.clone(),
                fields.iter().enumerate().map(value),
            ));
        }
        let pattern = fields
            .iter()
            .enumerate()
            .fold(0u64, |bits, (at, (_, _, present))| {
                bits | u64::from(Bits::get(present, item)) << at
            });
        let found = maker
            .shapes
            .borrow()
            .iter()
            .find(|(p, _)| *p == pattern)
            .map(|(_, shape)| shape.clone());
        let shape = match found {
            Some(shape) => shape,
            None => {
                let shape = Self::item_shape(fields, pattern);
                maker.shapes.borrow_mut().push((pattern, shape.clone()));
                shape
            }
        };
        let present = fields
            .iter()
            .enumerate()
            .filter(|(at, _)| pattern >> at & 1 == 1);
        match shape {
            Some(shape) => {
                Variable::from_object(VariableMap::from_shape(shape, present.map(value)))
            }
            None => {
                let mut map = VariableMap::with_capacity(fields.len());
                for (at, field) in present {
                    map.insert(field.0.clone(), value((at, field)));
                }
                Variable::from_object(map)
            }
        }
    }

    fn lanes(&self) -> &Lanes {
        self.lanes.get_or_init(|| {
            let count = self.count();
            let mut exact = true;
            let fields = self
                .fields
                .iter()
                .map(|(_, leaf, present)| {
                    leaf.validity(count)
                        .iter()
                        .zip(present.iter())
                        .map(|(v, p)| {
                            exact &= p & !v == 0;
                            v & p
                        })
                        .collect()
                })
                .collect();
            let alive = self.nulled.as_ref().map(|nulled| {
                let mut bits: Vec<u64> = nulled.iter().map(|w| !w).collect();
                bits.resize(count.div_ceil(64), u64::MAX);
                Bits::trim(&mut bits, count);
                bits
            });
            (fields, alive, exact)
        })
    }

    pub fn viewable(&self) -> bool {
        self.order.is_none() && self.lanes().2
    }

    pub(in crate::compiled) fn domain(&self) -> crate::compiled::vm::Domain<'_> {
        let (_, alive, _) = self.lanes();
        crate::compiled::vm::Domain {
            fields: self.parts(),
            children: self.count(),
            offsets: &self.offsets,
            present: Some((&self.valid, 0)),
            items: alive.as_ref().map(|bits| (bits.as_slice(), 0)),
        }
    }

    fn parts(&self) -> Vec<(&str, Column<'_>)> {
        let (valid, _, _) = self.lanes();
        self.fields
            .iter()
            .zip(valid)
            .map(|((key, leaf, _), bits)| {
                (
                    key.as_str(),
                    Column {
                        values: leaf.column().values,
                        validity: Some((bits.as_slice(), 0)),
                    },
                )
            })
            .collect()
    }

    pub fn valid(&self, row: usize) -> bool {
        Bits::get(&self.valid, row)
    }

    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        match self.valid(row) {
            true => Some((
                usize::try_from(*self.offsets.get(row)?).ok()?,
                usize::try_from(*self.offsets.get(row + 1)?).ok()?,
            )),
            false => None,
        }
    }

    pub fn count(&self) -> usize {
        self.offsets
            .last()
            .and_then(|o| usize::try_from(*o).ok())
            .unwrap_or(0)
    }

    pub fn fields(&self) -> &[Field<'a>] {
        &self.fields
    }

    pub fn offsets(&self) -> &[i32] {
        &self.offsets
    }

    pub fn validity(&self) -> &[u64] {
        &self.valid
    }

    pub fn items(&self) -> Option<Rc<[u64]>> {
        let (_, alive, _) = self.lanes();
        alive.as_deref().map(Rc::from)
    }

    pub fn object(fields: &[Field<'a>], item: usize) -> Variable {
        if fields
            .iter()
            .any(|(key, _, _)| !DotPath::plain(key.as_str()))
        {
            let object = Variable::empty_object();
            for (key, leaf, present) in fields {
                if Bits::get(present, item) {
                    object.escaped_insert(key.as_str(), leaf.get(item));
                }
            }
            return object;
        }
        let mut map = VariableMap::with_capacity(fields.len());
        for (key, leaf, present) in fields {
            if Bits::get(present, item) {
                map.insert(key.clone(), leaf.get(item));
            }
        }
        Variable::from_object(map)
    }

    pub fn get(&self, row: usize) -> Variable {
        if let Some(layout) = &self.layout {
            let Some((start, end)) = self.range(row) else {
                return Variable::Null;
            };
            return Variable::from_array(
                (start..end)
                    .map(|item| {
                        if self.nulled.as_ref().is_some_and(|n| Bits::get(n, item)) {
                            return Variable::Null;
                        }
                        let map = layout.build(&|at| {
                            let (_, leaf, present) = &self.fields[at];
                            Bits::get(present, item).then(|| leaf.get(item))
                        });
                        Variable::from_object(map.unwrap_or_default())
                    })
                    .collect(),
            );
        }
        if let (Some(maker), Some((start, end))) = (self.maker(), self.range(row)) {
            return Variable::from_array((start..end).map(|item| self.made(maker, item)).collect());
        }
        match self.range(row) {
            Some((start, end)) => Variable::from_array(
                (start..end)
                    .map(
                        |item| match self.nulled.as_ref().is_some_and(|n| Bits::get(n, item)) {
                            true => Variable::Null,
                            false => Self::object(self.ordered_fields(), item),
                        },
                    )
                    .collect(),
            ),
            None => Variable::Null,
        }
    }

    fn materialize(&self, wrap: fn(Rc<[Variable]>) -> Materialized) -> &Rc<[Variable]> {
        match self
            .dense
            .get_or_init(|| wrap((0..self.rows).map(|row| self.get(row)).collect()))
        {
            Materialized::Shared(rows) | Materialized::Response(rows) => rows,
        }
    }

    pub(super) fn dense(&self) -> &Rc<[Variable]> {
        self.materialize(Materialized::Shared)
    }

    // Evaluation is over. The response is private until trace rendering
    // finishes. Preserve the origin of any existing materialization.
    pub(in crate::compiled) fn response(&self) -> Rc<[Variable]> {
        self.materialize(Materialized::Response).clone()
    }
}

pub(crate) enum Items<'a> {
    Input {
        column: Column<'a>,
        mask: Option<Rc<[u64]>>,
    },
    Records(Rc<Records<'a>>),
}

impl<'a> Items<'a> {
    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        match self {
            Items::Input { column, mask } => {
                match mask.as_ref().is_none_or(|m| Bits::get(m, row)) {
                    true => column.range(row),
                    false => None,
                }
            }
            Items::Records(records) => records.range(row),
        }
    }

    pub fn count(&self) -> usize {
        match self {
            Items::Input { column, .. } => match column.values {
                Values::List { child, .. } => child.column().len(),
                _ => 0,
            },
            Items::Records(records) => records.count(),
        }
    }

    pub fn fields(&self) -> Option<Vec<Field<'a>>> {
        if matches!(self, Items::Records(records) if records.order.is_some()) {
            return None;
        }
        self.columns()
    }

    // A loop binding individual keys can use logical columns even when
    // exposing the entire receiver would require a per-item field order.
    pub fn columns(&self) -> Option<Vec<Field<'a>>> {
        match self {
            Items::Records(records) if records.nulled.is_some() => None,
            Items::Records(records) => Some(records.fields.clone()),
            Items::Input { column, .. } => {
                let Values::List {
                    child: Dictionary::Column(child),
                    ..
                } = column.values
                else {
                    return None;
                };
                let Values::Struct { fields, len } = child.values else {
                    return None;
                };
                let rows = child
                    .validity
                    .map(|(bits, offset)| Bits::window(bits, offset, len));
                Some(
                    fields
                        .iter()
                        .map(|(name, field)| {
                            let mut present = Bits::present(field.validity, len);
                            if let Some(rows) = &rows {
                                present.iter_mut().zip(rows).for_each(|(p, r)| *p &= r);
                            }
                            (
                                Symbol::from(*name),
                                Leaf::input(*field, len),
                                Rc::from(present),
                            )
                        })
                        .collect(),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn response_materialization_keeps_the_trace_on_columns_unless_rows_escaped() {
        let make = || Records::new(1, vec![0, 1], vec![1], Vec::new(), None);
        let private = make();
        let result = private.response();
        assert!(private.unexposed());
        assert!(Rc::ptr_eq(&result, private.dense()));
        assert!(private.unexposed());

        let shared = make();
        let previous = shared.dense();
        assert!(!shared.unexposed());
        assert!(Rc::ptr_eq(previous, &shared.response()));
        assert!(!shared.unexposed());
    }

    #[test]
    fn sparse_order_survives_delete_reinsert_selection_and_concatenation() {
        let field = |name: &str, value: i64, mask: u64| -> Field<'static> {
            let values = vec![Variable::from(json!(value)); 2];
            (
                Symbol::from(name),
                Leaf::Any(values.into()),
                Rc::from([mask]),
            )
        };
        let mut fields = vec![field("a", 1, 1), field("b", 2, 3)];
        let mut order = None;
        let mut write = |index: usize, update: Field<'static>| {
            Records::update_order(&mut order, &fields, index, &update);
            if index == fields.len() {
                fields.push(update);
            } else {
                fields[index] = update;
            }
        };
        write(0, field("a", 3, 3));
        write(2, field("c", 4, 3));
        write(0, field("a", 5, 2));
        write(0, field("a", 6, 3));
        let records = Records::new(2, vec![0, 1, 2], vec![3], fields, None).with_order(order);
        let first = r#"[{"b":2,"c":4,"a":6}]"#;
        let second = r#"[{"b":2,"a":6,"c":4}]"#;
        let render = |v| serde_json::to_string(&v).unwrap();
        assert_eq!(render(records.get(0)), first);
        assert_eq!(render(records.get(1)), second);
        assert_eq!(records.fields().len(), 3);
        let selected = records.pick(&[1, 0]);
        let spread = selected.spread(&[0, 2], 3).unwrap();
        let masked = spread.masked(vec![4]);
        assert_eq!(masked.get(0), Variable::Null);
        assert_eq!(render(masked.get(2)), first);
        let parts = [
            Leaf::Records(Rc::new(records)),
            Leaf::Records(Rc::new(selected)),
        ];
        let positions: Rc<[(usize, usize)]> = Rc::from([(0, 0), (0, 1), (1, 0), (1, 1)]);
        let output = Records::concatenate(&parts, &positions).unwrap();
        for (row, want) in [first, second, second, first].into_iter().enumerate() {
            assert_eq!(render(output.get(row)), want);
            let mut bytes = Vec::new();
            super::super::Json::of(&output).write(row, &mut bytes);
            assert_eq!(bytes.as_slice(), want.as_bytes());
        }
    }
}
