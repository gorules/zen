//! Metadata probes never return a Variable, even by reference. An object
//! or array behind &Variable can be mutated via its interior handle.
//! Resolving a dictionary key or an item span requires no row construction.
use super::occurrence::{Path as OccurrencePath, Projection};
use super::{FieldLayers, Input, Leaf, NativeRows};
use crate::compiled::census::Census;
use crate::compiled::runtime::{MemberUse, Object};
use std::rc::Rc;
use zen_expression::lane::{Column, LengthInput, LengthView, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

mod comparison;
pub(crate) use comparison::ListComparison;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    Null,
    Object,
    List(usize),
    Boolean,
    Number,
    String,
    Other,
}

impl Shape {
    pub(crate) fn irregular(self) -> bool {
        !matches!(self, Self::Object | Self::Null)
    }

    fn receiver(self) -> Self {
        match self {
            Self::String | Self::Number => Self::Other,
            shape => shape,
        }
    }

    pub(super) fn of(value: &Variable) -> Self {
        match value {
            Variable::Null => Self::Null,
            Variable::Object(_) => Self::Object,
            Variable::Array(items) => Self::List(items.borrow().len()),
            Variable::Bool(_) => Self::Boolean,
            Variable::Number(_) => Self::Number,
            Variable::String(_) => Self::String,
            _ => Self::Other,
        }
    }

    pub(crate) fn column(column: Column<'_>, row: usize) -> Self {
        let Some((column, row)) = resolve(column, row) else {
            return Self::Null;
        };
        match column.values {
            Values::Struct { .. } => Self::Object,
            Values::List { .. } => column
                .list_range(row)
                .map_or(Self::Null, |(a, b)| Self::List(b - a)),
            Values::Any(values) => values.get(row).map_or(Self::Null, Self::of),
            _ if column.null(row) => Self::Null,
            Values::Bool { .. } => Self::Boolean,
            Values::Scaled { .. }
            | Values::Dec(_)
            | Values::I64(_)
            | Values::F64(_)
            | Values::Decimal128(_)
            | Values::Float64(_) => Self::Number,
            Values::Text { .. }
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_)
            | Values::Temporal(_) => Self::String,
            _ => Self::Other,
        }
    }
}

pub(super) fn resolve<'a>(mut column: Column<'a>, mut row: usize) -> Option<(Column<'a>, usize)> {
    loop {
        if !column.valid(row) {
            return None;
        }
        let Values::Dict { values, .. } = column.values else {
            return Some((column, row));
        };
        row = column.code(row)?;
        column = values.column();
    }
}

// Value equality for merges, not Lane's coercing comparison. A decimal
// compares numerically and its previous representation survives equality.
// Unknown cells, including dates and containers, confer no such proof.
#[derive(PartialEq)]
pub(crate) enum Scalar<'s> {
    Null,
    Number(rust_decimal::Decimal),
    Bool(bool),
    Text(&'s str),
}

impl<'s> Scalar<'s> {
    fn variable(value: Option<&'s Variable>) -> Option<Self> {
        Some(match value {
            None | Some(Variable::Null) => Self::Null,
            Some(Variable::Number(n)) => Self::Number(*n),
            Some(Variable::Bool(b)) => Self::Bool(*b),
            Some(Variable::String(s)) => Self::Text(s.as_ref()),
            _ => return None,
        })
    }

    // The caller resolved validity and dictionary codes.
    fn column(column: Column<'s>, at: usize) -> Option<Self> {
        Some(match column.values {
            Values::Any(values) => return Self::variable(values.get(at)),
            Values::Bool { .. } => Scalar::Bool(column.boolean(at)?),
            Values::Scaled { .. }
            | Values::I64(_)
            | Values::Dec(_)
            | Values::F64(_)
            | Values::Decimal128(_)
            | Values::Float64(_) => column.number(at).map_or(Scalar::Null, Scalar::Number),
            Values::Strs(_)
            | Values::Text { .. }
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. }
            | Values::Temporal(_) => column.text(at).map_or(Scalar::Null, Scalar::Text),
            _ => return None,
        })
    }
}

impl Leaf<'_> {
    fn scalar_at(&self, row: usize, read: bool) -> Option<Scalar<'_>> {
        let Some((base, at)) = self.origin(row) else {
            return Some(Scalar::Null);
        };
        let column = match base {
            Self::Input(input) if read => input.column,
            Self::Joined(join) if read => join.array().column(),
            _ => base.native_storage()?,
        };
        let Some((column, at)) = resolve(column, at) else {
            return Some(Scalar::Null);
        };
        Scalar::column(column, at)
    }

    pub(crate) fn scalar_equal(&self, row: usize, other: &Self, at: usize) -> Option<bool> {
        Some(self.scalar_at(row, false)? == other.scalar_at(at, false)?)
    }

    // A singleton has no other cells to prove. Resolve its validity and
    // dictionary slot without opening a receiver or a deferred adapter.
    pub(crate) fn singleton_scalar(&self) -> bool {
        self.len() == 1 && self.scalar_at(0, false).is_some()
    }

    // An actual trace read can resolve a foreign or joined buffer. A date
    // adapter may still need the normal point conversion. Keep its result
    // alive only for the comparison or capture, without lending a handle.
    pub(crate) fn trace_scalar<'s>(
        &'s self,
        row: usize,
        scratch: &'s mut Option<Variable>,
    ) -> Option<Scalar<'s>> {
        if let Some(value) = self.scalar_at(row, true) {
            return Some(value);
        }
        Census::domain("trace table scalar fallbacks", 1, 0);
        Scalar::variable(Some(scratch.insert(self.materialize(row))))
    }
}

// Count native reconstruction at the actual conversion, including a
// dictionary or gather fallback. Lane still defines the decoded value.
pub(crate) fn materialize_native(column: Column<'_>, row: usize) -> Variable {
    if matches!(
        column.values,
        Values::List { .. } | Values::Struct { .. } | Values::Dict { .. }
    ) {
        if let Some((source, _)) = resolve(column, row) {
            match source.values {
                Values::List { .. } => Census::domain("native list materialized", 1, 0),
                Values::Struct { .. } => Census::domain("native object materialized", 1, 0),
                _ => {}
            }
        }
    }
    column.variable(row)
}

// No Deref, conversion to a handle or raw Lane column. This capability
// can be passed to admission, validation and trace classification.
#[derive(Clone, Copy)]
pub(crate) struct Borrowed<'s, 'a>(&'s Leaf<'a>);

impl<'a> Leaf<'a> {
    // A plain scalar buffer or an existing dynamic cell can be borrowed
    // at a different ordinal. Structural sources can instead own receiver
    // directories, or need a return, length or date adapter.
    pub(crate) fn flat_operand(&self, rows: usize) -> bool {
        // Logical length alone doesn't authorize a gather. A foreign
        // buffer can be shorter, and scaled values have two buffers.
        let covers = |column: Column<'_>| match column.values {
            Values::Scaled { mant, scale } => rows <= mant.len().min(scale.len()),
            _ => rows <= column.len(),
        };
        match self {
            Self::Any(values) => values.len() == rows,
            Self::Joined(join) => join.rows == rows,
            Self::Typed(array) => {
                array.len() == rows
                    && !matches!(array.store(), super::Store::List { .. })
                    && covers(array.column())
            }
            Self::Input(input) => {
                input.rows == rows && !NativeRows::structural(input.column) && covers(input.column)
            }
            Self::Masked(m) => m.inner.flat_operand(rows),
            _ => false,
        }
    }

    // The scatter constructor proved increasing, unique ordinals. A
    // sibling mask of the same size is insufficient, as is a partial
    // match after a fault. Never strip a mask outside the scatter.
    pub(crate) fn compact_operand(&self, at: &[usize]) -> Option<(&Rc<[usize]>, &Self)> {
        let Self::Scattered(part) = self else {
            return None;
        };
        let positions = &part.positions;
        if (!std::ptr::eq(positions.as_ref(), at) && positions.as_ref() != at)
            || at.last().is_some_and(|&i| i >= part.rows)
            || !part.inner.flat_operand(at.len())
        {
            return None;
        }
        Some((positions, &part.inner))
    }

    pub(crate) fn read(&self) -> Borrowed<'_, 'a> {
        Borrowed(self)
    }
}

impl LengthView for Leaf<'_> {
    fn length_input(&self, row: usize) -> LengthInput {
        let Some((source, at)) = self.origin(row) else {
            return LengthInput::Scalar(Variable::Null);
        };
        if matches!(source, Self::List(_) | Self::Dated(_)) {
            if let Some(Variable::Array(items)) = self.lent_row(row) {
                Census::domain("list live lengths", 1, 0);
                return LengthInput::Items(items.borrow().len());
            }
            if let Self::List(list) = source {
                return list
                    .range(at)
                    .map_or(LengthInput::Scalar(Variable::Null), |(a, b)| {
                        LengthInput::Items(b - a)
                    });
            }
        }
        let cell = Cell::Stored(source, at);
        match cell.shape() {
            Shape::List(n) => LengthInput::Items(n),
            Shape::Object => LengthInput::Object,
            Shape::Null => LengthInput::Scalar(Variable::Null),
            // Preserve date conversions and source text for the builtin.
            _ => LengthInput::Scalar(cell.materialize()),
        }
    }
}

impl Borrowed<'_, '_> {
    pub(crate) fn shape(self, row: usize) -> Shape {
        let logical = row;
        let Some((base, row)) = self.0.origin(row) else {
            return Shape::Null;
        };
        match base {
            Leaf::Any(values) => values.get(row).map_or(Shape::Null, Shape::of),
            Leaf::Object(_) => Shape::Object,
            Leaf::Input(input) => Shape::column(input.column, row),
            Leaf::Typed(array) => Shape::column(array.column(), row),
            Leaf::Joined(join) => Shape::column(join.array().column(), row),
            Leaf::Records(records) => records
                .range(row)
                .map_or(Shape::Null, |(a, b)| Shape::List(b - a)),
            Leaf::List(list) => {
                if let Some(Variable::Array(items)) = self.0.lent_row(logical) {
                    // Null/type probes do not require access to the payload.
                    if let Ok(items) = items.try_borrow() {
                        return Shape::List(items.len());
                    }
                }
                list.range(row)
                    .map_or(Shape::Null, |(a, b)| Shape::List(b - a))
            }
            // Dating may change a scalar into a date. It preserves the
            // receiver shape, validity and list offsets used by guards.
            Leaf::Dated(dated) => dated.active().read().shape(row).receiver(),
            _ => unreachable!("origin peels selections"),
        }
    }

    pub(crate) fn member(self, row: usize, path: &str) -> Shape {
        if path.is_empty() {
            return self.shape(row);
        }
        let Some((base, at)) = self.0.origin(row) else {
            return Shape::Null;
        };
        if let Leaf::Object(object) = base {
            return object.shape(at, path);
        }
        if let Leaf::Dated(dated) = base {
            // A dated wrapper is a value boundary even when its raw
            // representation happens to be a native struct.
            let Some((raw, at)) = dated.active().origin(at) else {
                return Shape::Null;
            };
            if let Leaf::Object(object) = raw {
                return object.shape(at, path).receiver();
            }
            return project(raw, at, path, false)
                .map_or(Shape::Null, |cell| cell.shape().receiver());
        }
        let mut view = self.0;
        while let Leaf::Masked(mask) = view {
            view = &mask.inner;
        }
        let direct = match view {
            Leaf::Picked(pick) => matches!(pick.source, Leaf::Input(_)),
            Leaf::Input(_) => true,
            _ => false,
        };
        project(base, at, path, direct).map_or(Shape::Null, |cell| cell.shape())
    }
}

// Keep the address private. Only an explicit value operation may turn a
// selected cell into a handle. A missing member differs from a present null.
enum Cell<'s, 'a> {
    Stored(&'s Leaf<'a>, usize),
    Subrecord(&'s Object<'a>, &'s str, usize),
    Native(&'s Column<'a>, usize),
    Linked(Rc<Input<'a>>, usize),
    Dynamic(Variable),
}

impl Cell<'_, '_> {
    fn shape(&self) -> Shape {
        match self {
            Self::Stored(field, row) => field.read().shape(*row),
            Self::Subrecord(object, path, row) => object.shape(*row, path),
            Self::Native(column, row) => Shape::column(**column, *row),
            Self::Linked(input, row) => Shape::column(input.column, *row),
            Self::Dynamic(value) => Shape::of(value),
        }
    }

    fn materialize(self) -> Variable {
        match self {
            Self::Stored(field, row) => field.materialize(row),
            Self::Subrecord(object, path, row) => {
                object.member(row, path).unwrap_or(Variable::Null)
            }
            Self::Native(column, row) => materialize_native(*column, row),
            Self::Linked(input, row) => materialize_native(input.column, row),
            Self::Dynamic(value) => value,
        }
    }
}

fn object_member(mut value: Variable, path: &str) -> Option<Variable> {
    for key in path.split('.') {
        let object = value.as_object()?;
        let child = object.borrow().get_str(&DotPath::unescape(key)).cloned()?;
        value = child;
    }
    Some(value)
}

fn project<'s>(base: &'s Leaf<'_>, row: usize, path: &str, direct: bool) -> Option<Cell<'s, 's>> {
    let column = match base {
        Leaf::Any(values) => Column::new(Values::Any(values)),
        Leaf::Input(input) => input.column,
        Leaf::Typed(array) => array.column(),
        Leaf::Dated(dated) => {
            let (raw, at) = dated.active().origin(row)?;
            return project(raw, at, path, false);
        }
        _ => return None,
    };
    project_column(column, row, path, direct, None)
}

// A projection has one path. At any depth the suffix length identifies
// the segment, and the immutable field slice identifies the layout. Bind
// just its matching ordinals once, even for repeated dictionary keys.
type Candidates<'a> = ahash::HashMap<
    (*const [(&'a str, Column<'a>)], usize),
    smallvec::SmallVec<[&'a Column<'a>; 1]>,
>;

fn project_column<'a>(
    mut column: Column<'a>,
    mut row: usize,
    mut path: &str,
    mut direct: bool,
    mut indexed: Option<&mut Candidates<'a>>,
) -> Option<Cell<'a, 'a>> {
    loop {
        // A scalar cannot satisfy a remaining member path. Reject it
        // before checking any value-dependent conversion or presence.
        match column.values {
            Values::Dict { .. } => direct = false,
            Values::Struct { .. } | Values::Any(_) => {}
            _ => return None,
        }
        (column, row) = resolve(column, row)?;
        match column.values {
            Values::Struct { fields, .. } => {
                let (name, rest) = path.split_once('.').unwrap_or((path, ""));
                // The descriptor picks the first field. A decoded object
                // instead keeps the last present occurrence, even if null.
                let child = if let Some(index) = indexed.as_deref_mut() {
                    let matches = index
                        .entry((std::ptr::from_ref(fields), path.len()))
                        .or_insert_with(|| {
                            Census::domain("length member fields bound", fields.len(), 0);
                            let key = DotPath::unescape(name);
                            fields
                                .iter()
                                .rev()
                                .filter_map(|(name, field)| {
                                    (*name == key.as_ref()).then_some(field)
                                })
                                .collect()
                        });
                    matches.iter().copied().find(|field| field.valid(row))?
                } else if direct {
                    column.field(&DotPath::unescape(name))?
                } else {
                    let key = DotPath::unescape(name);
                    &fields
                        .iter()
                        .rev()
                        .find(|(name, child)| *name == key.as_ref() && child.valid(row))?
                        .1
                };
                if rest.is_empty() {
                    return Some(Cell::Native(child, row));
                }
                column = *child;
                path = rest;
            }
            Values::Any(values) => {
                return object_member(values.get(row)?.clone(), path).map(Cell::Dynamic);
            }
            _ => return None,
        }
    }
}

impl<'a> Leaf<'a> {
    // A sparse Lane issue is a read of the existing argument. If another
    // operand triggers a gather, keep this argument's already lent rows.
    pub(crate) fn operand_view(&self, selected: Option<&Rc<[usize]>>, usage: MemberUse) -> Self {
        let Some(at) = selected else {
            return self.clone();
        };
        if let Some((_, inner)) = self.compact_operand(at) {
            Census::domain("compact operand rows", at.len(), 0);
            return inner.clone();
        }
        if usage == MemberUse::Length && self.has_lent_list() {
            Census::domain("length argument rows", at.len(), 0);
        }
        self.borrow_rows(at)
    }

    fn member_cell(&self, row: usize) -> Option<Cell<'_, 'a>> {
        // The parent path must precede the field's own selections.
        // Keep both until the length adapter can resolve the entire row.
        let (field, pos) = self.origin(row)?;
        if field.escaped_origin(pos).is_some() || matches!(field, Self::List(_) | Self::Dated(_)) {
            return field.present_at(pos).then_some(Cell::Stored(self, row));
        }
        Some(Cell::Stored(field, pos))
    }

    // A structural projection can have lent its list through another
    // operand. Preserve the existing input identity through every unique
    // ancestor, even on the indirect path for masked native parents.
    fn linked_list(
        input: &Rc<Input<'a>>,
        mut row: usize,
        path: &str,
        parents: &mut OccurrencePath,
        usage: MemberUse,
    ) -> Option<(Rc<Input<'a>>, usize)> {
        let mut input = input.clone();
        for name in path.split('.') {
            let members = match input.receivers.get() {
                Some(super::records::packed::NativeReceivers::Members(members)) => members.as_ref(),
                None if usage == MemberUse::Value
                    && NativeRows::structural(input.column)
                    && input.column.items().is_none() =>
                {
                    input.members()
                }
                _ => return None,
            };
            let (fields, at, key) = members.reached(input.column, row, parents)?;
            let name = DotPath::unescape(name);
            let slot = match input.descriptor.member_slot(fields, &name) {
                Ok(slot) => slot?,
                Err(()) => {
                    if members.conflicts.get().is_none() {
                        FieldLayers::bind(fields.iter().map(|(key, _)| *key))
                            .retain_conflicts(&input, fields);
                    }
                    members
                        .conflicts
                        .get()?
                        .get(name.as_ref())?
                        .iter()
                        .copied()
                        .rev()
                        .find(|&i| fields[i].1.valid(at))?
                }
            };
            let field = &fields[slot].1;
            if !field.valid(at) || !NativeRows::structural(*field) {
                return None;
            }
            let child = if usage == MemberUse::Value {
                members.link(&input, slot, field)
            } else {
                members.slots.borrow().get(&slot)?.clone()
            };
            let Self::Input(child) = child else {
                return None;
            };
            input = child;
            row = key;
        }
        (usage == MemberUse::Value || input.receivers.get().is_some()).then_some((input, row))
    }

    fn projected_length_cell<'s>(
        &'s self,
        row: usize,
        mut path: &'s str,
        index: &mut Candidates<'a>,
        parents: &mut OccurrencePath,
    ) -> Option<Cell<'s, 'a>> {
        let (mut leaf, mut at) = parents.extend(self, row)?;
        while let Self::Object(object) = leaf {
            let Some((child, tail)) = object.member_source(path) else {
                return Some(Cell::Subrecord(object, path, at));
            };
            if tail.is_empty() {
                return child.member_cell(at);
            }
            (leaf, at) = parents.extend(child, at)?;
            path = tail;
        }
        match leaf {
            Self::Input(input) => {
                if let Some((linked, key)) =
                    Self::linked_list(input, at, path, parents, MemberUse::Length)
                {
                    return Some(Cell::Linked(linked, key));
                }
                project_column(input.column, at, path, false, Some(index))
            }
            Self::Dated(dated) => {
                // A resolved conversion can own live replacements. A
                // pending declaration preserves container shape, but a
                // scalar still needs its converted value for Lane.
                let cell = dated
                    .active()
                    .projected_length_cell(at, path, index, parents)?;
                if !std::ptr::eq(dated.active(), dated.raw())
                    || matches!(cell.shape(), Shape::List(_) | Shape::Object | Shape::Null)
                {
                    return Some(cell);
                }
                leaf.materialize_member_at(at, path).map(Cell::Dynamic)
            }
            _ => leaf.materialize_member_at(at, path).map(Cell::Dynamic),
        }
    }

    // A mixed length operand keeps the coordinates of reached stored
    // and native members. Only opaque cells use value projection. This
    // view never escapes into an ordinary read or receiver cache.
    pub(crate) fn project_lengths(&self, path: &str) -> Self {
        let mut index = Candidates::default();
        Self::length_rows("length member rows", self.len(), |row, parents| {
            self.projected_length_cell(row, path, &mut index, parents)
        })
    }

    // Keep a stored list or a structural parent containing one in its
    // original coordinates. Opaque values use ordinary conversion.
    pub(crate) fn project_list_members(&self, path: &str) -> Self {
        Self::length_rows("packed member rows", self.len(), |row, parents| {
            let (mut field, mut at) = parents.extend(self, row)?;
            let mut path = path;
            while let Self::Object(object) = field {
                let Some((child, tail)) = object.member_source(path) else {
                    return Some(Cell::Subrecord(object, path, at));
                };
                if tail.is_empty() {
                    if child.can_lend() {
                        return Some(Cell::Stored(child, at));
                    }
                    break;
                }
                (field, at) = parents.extend(child, at)?;
                path = tail;
            }
            if let Self::Input(input) = field {
                if let Some((linked, key)) =
                    Self::linked_list(input, at, path, parents, MemberUse::Value)
                {
                    return Some(Cell::Linked(linked, key));
                }
            }
            field.materialize_member_at(at, path).map(Cell::Dynamic)
        })
    }

    fn length_rows<'s>(
        metric: &'static str,
        rows: usize,
        mut cell: impl FnMut(usize, &mut OccurrencePath) -> Option<Cell<'s, 'a>>,
    ) -> Self
    where
        'a: 's,
    {
        let mut projection = Projection::default();
        Census::domain(metric, rows, size_of::<(usize, usize)>());
        let mut sources = Vec::new();
        let mut slots = ahash::HashMap::default();
        let mut stored = ahash::HashMap::default();
        let mut records = ahash::HashMap::default();
        let mut linked = ahash::HashMap::default();
        let mut aligned = true;
        let mut values = Vec::new();
        let mut missing = None;
        let mut dynamic = None;
        let mut located = Vec::with_capacity(rows);
        for row in 0..rows {
            let mut path = OccurrencePath::default();
            located.push(match cell(row, &mut path) {
                Some(Cell::Stored(field, at)) => {
                    if field.can_lend() {
                        projection.retain(row, path);
                    }
                    let slot = stored.entry(std::ptr::from_ref(field)).or_insert_with(|| {
                        sources.push(field.clone());
                        sources.len() - 1
                    });
                    (*slot, at)
                }
                Some(Cell::Subrecord(object, suffix, at)) => {
                    // One projection has a single path. The same suffix
                    // on the same immutable object needs one directory.
                    let key = (std::ptr::from_ref(object), suffix.len());
                    let slot = records.entry(key).or_insert_with(|| {
                        let field = object
                            .subrecord(suffix)
                            .unwrap_or_else(|| Self::missing(object.rows()));
                        sources.push(field);
                        sources.len() - 1
                    });
                    if sources[*slot].can_lend() {
                        projection.retain(row, path);
                    }
                    (*slot, at)
                }
                Some(Cell::Linked(input, at)) => {
                    aligned &= at == row;
                    projection.retain(row, path);
                    let slot = linked.entry(Rc::as_ptr(&input)).or_insert_with(|| {
                        sources.push(Self::Input(input));
                        sources.len() - 1
                    });
                    (*slot, at)
                }
                Some(Cell::Native(field, at)) => {
                    let slot = slots.entry(std::ptr::from_ref(field)).or_insert_with(|| {
                        sources.push(Self::input(*field, field.len()));
                        sources.len() - 1
                    });
                    (*slot, at)
                }
                Some(Cell::Dynamic(value)) => {
                    let slot = dynamic.get_or_insert_with(|| {
                        sources.push(Self::nulls(0));
                        sources.len() - 1
                    });
                    values.push(value);
                    (*slot, values.len() - 1)
                }
                None => *missing.get_or_insert_with(|| {
                    sources.push(Self::missing(1));
                    (sources.len() - 1, 0)
                }),
            });
        }
        if let Some(slot) = dynamic {
            if values.len() == rows {
                return Self::Any(values.into());
            }
            sources[slot] = Self::Any(values.into());
        }
        // A uniform linked member is still a selection of one native
        // descriptor. Preserve that descriptor, its masks and occurrence
        // paths so direct scalar reads can borrow the original columns.
        if linked.len() == 1 && sources.len() == 1 + usize::from(missing.is_some()) {
            let slot = *linked.values().next().expect("one native source");
            let mode = projection.finish();
            let source = sources.swap_remove(slot);
            if aligned
                && missing.is_none()
                && source.len() == rows
                && matches!(mode, super::Occurrences::Borrowed)
            {
                return source;
            }
            let mask = missing.map(|_| super::Bits::of(rows, |row| located[row].0 == slot));
            let keys = located.into_iter().map(|(_, row)| row).collect();
            let selected =
                source.select_as(&crate::compiled::core::list::Positions::Rows(keys), &mode);
            return match mask {
                Some(bits) => Self::masked(selected, &bits.into()),
                None => selected,
            };
        }
        // These addresses are already flat. An ordinary identity rejoin
        // could restore the source's lent shells over a distinct gather.
        Self::routed(
            sources,
            super::views::Locations::Dense(located.into()),
            projection.finish(),
        )
    }

    // Direct native projections are already handled at the descriptor
    // level. Crossing a dictionary or stitched view decodes only the
    // selected cell. Dating still owns its conversion and identity rules.
    pub(crate) fn materialize_member_at(&self, row: usize, path: &str) -> Option<Variable> {
        let (base, at) = self.origin(row)?;
        if let Leaf::Object(object) = base {
            return object.member(at, path);
        }
        if let Leaf::Dated(dated) = base {
            if base.read().shape(at) != Shape::Object {
                return None;
            }
            return object_member(dated.materialize(at), path);
        }
        project(base, at, path, false).map(Cell::materialize)
    }
}
