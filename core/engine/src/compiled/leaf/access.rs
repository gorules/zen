//! Metadata probes never return a Variable, even by reference. An object
//! or array behind &Variable can be mutated via its interior handle.
//! Resolving a dictionary key or an item span requires no row construction.
use super::Leaf;
use crate::compiled::census::Census;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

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

    fn of(value: &Variable) -> Self {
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
            Values::Scaled { .. } | Values::Dec(_) | Values::I64(_) | Values::F64(_) => {
                Self::Number
            }
            Values::Text { .. }
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => Self::String,
            _ => Self::Other,
        }
    }
}

fn resolve<'a>(mut column: Column<'a>, mut row: usize) -> Option<(Column<'a>, usize)> {
    loop {
        column = column.resolved();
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
    pub(crate) fn read(&self) -> Borrowed<'_, 'a> {
        Borrowed(self)
    }
}

impl Borrowed<'_, '_> {
    pub(crate) fn shape(self, row: usize) -> Shape {
        let Some((base, row)) = self.0.origin(row) else {
            return Shape::Null;
        };
        match base {
            Leaf::Any(values) => values.get(row).map_or(Shape::Null, Shape::of),
            Leaf::Input(input) => Shape::column(input.column, row),
            Leaf::Typed(array) => Shape::column(array.column(), row),
            Leaf::Records(records) => records
                .range(row)
                .map_or(Shape::Null, |(a, b)| Shape::List(b - a)),
            Leaf::List(list) => list
                .range(row)
                .map_or(Shape::Null, |(a, b)| Shape::List(b - a)),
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
        if let Leaf::Dated(dated) = base {
            // A dated wrapper is a value boundary even when its raw
            // representation happens to be a native struct.
            let Some((raw, at)) = dated.active().origin(at) else {
                return Shape::Null;
            };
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
enum Cell<'a> {
    Native(Column<'a>, usize),
    Dynamic(Variable),
}

impl Cell<'_> {
    fn shape(self) -> Shape {
        match self {
            Self::Native(column, row) => Shape::column(column, row),
            Self::Dynamic(value) => Shape::of(&value),
        }
    }

    fn materialize(self) -> Variable {
        match self {
            Self::Native(column, row) => materialize_native(column, row),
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

fn project<'s>(
    base: &'s Leaf<'_>,
    row: usize,
    mut path: &str,
    mut direct: bool,
) -> Option<Cell<'s>> {
    let mut column = match base {
        Leaf::Any(values) => Column::new(Values::Any(values)),
        Leaf::Input(input) => input.column,
        Leaf::Typed(array) => array.column(),
        Leaf::Dated(dated) => {
            let (raw, at) = dated.active().origin(row)?;
            return project(raw, at, path, false);
        }
        _ => return None,
    };
    let mut row = row;
    loop {
        direct &= !matches!(column.resolved().values, Values::Dict { .. });
        (column, row) = resolve(column, row)?;
        match column.values {
            Values::Struct { fields, .. } => {
                let (name, rest) = path.split_once('.').unwrap_or((path, ""));
                let key = DotPath::unescape(name);
                // The descriptor picks the first field. A decoded object
                // instead keeps the last present occurrence, even if null.
                column = if direct {
                    *column.field(&key)?
                } else {
                    fields
                        .iter()
                        .rev()
                        .find(|(name, child)| *name == key.as_ref() && child.resolved().valid(row))?
                        .1
                };
                if rest.is_empty() {
                    return Some(Cell::Native(column, row));
                }
                path = rest;
            }
            Values::Any(values) => {
                return object_member(values.get(row)?.clone(), path).map(Cell::Dynamic);
            }
            _ => return None,
        }
    }
}

impl Leaf<'_> {
    // Direct native projections are already handled at the descriptor
    // level. Crossing a dictionary or stitched view decodes only the
    // selected cell. Dating still owns its conversion and identity rules.
    pub(crate) fn materialize_member_at(&self, row: usize, path: &str) -> Option<Variable> {
        let (base, at) = self.origin(row)?;
        if let Leaf::Dated(dated) = base {
            if base.read().shape(at) != Shape::Object {
                return None;
            }
            return object_member(dated.materialize(at), path);
        }
        project(base, at, path, false).map(Cell::materialize)
    }
}
