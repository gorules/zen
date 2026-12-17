//! Separate incompatible object layouts before building a shared policy sheet.
//! Layout includes field order (observable via keys) and the distinction between
//! a missing member, a null, a list and a record. Scalar values are never keys.
use crate::compiled::input;
use crate::compiled::leaf::{Array, Leaf};
use crate::compiled::shred::Shredder;
use ahash::HashMap;
use std::sync::Arc;
use zen_expression::lane::Column;
use zen_expression::lane::{Bits, Columns, Dictionary, Values};
use zen_expression::Variable;

#[derive(Default)]
struct Layout(Vec<u8>);

impl Layout {
    fn append(&mut self, value: &Variable) {
        match value {
            Variable::Object(_) | Variable::Array(_) => self.container(value),
            Variable::Null => self.0.push(b'n'),
            _ => self.0.push(b'v'),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn container(&mut self, value: &Variable) {
        match value {
            Variable::Object(fields) => {
                self.0.push(b'{');
                for (key, child) in fields.borrow().iter() {
                    self.0.push(b'k');
                    self.0.extend_from_slice(&key.len().to_le_bytes());
                    self.0.extend_from_slice(key.as_bytes());
                    self.append(child);
                }
                self.0.push(b'}');
            }
            Variable::Array(values) => {
                self.0.push(b'[');
                // A longer list of the same record type has the same layout.
                let mut last = None;
                for child in values.borrow().iter() {
                    let at = self.0.len();
                    self.append(child);
                    if last.is_some_and(|start: usize| self.0[start..at] == self.0[at..]) {
                        self.0.truncate(at);
                    } else {
                        last = Some(at);
                    }
                }
                self.0.push(b']');
            }
            _ => unreachable!(),
        }
    }
}

pub(super) fn groups<'a>(inputs: impl Iterator<Item = &'a Variable>) -> Vec<Vec<usize>> {
    partition(inputs, |shape, value| shape.append(value))
}

fn partition<T>(
    inputs: impl Iterator<Item = T>,
    mut describe: impl FnMut(&mut Layout, T),
) -> Vec<Vec<usize>> {
    let mut layout = Layout::default();
    let mut known = HashMap::<Vec<u8>, usize>::default();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (row, input) in inputs.enumerate() {
        layout.0.clear();
        describe(&mut layout, input);
        let group = match known.get(&layout.0) {
            Some(&index) => index,
            None => {
                let index = groups.len();
                known.insert(layout.0.clone(), index);
                groups.push(Vec::new());
                index
            }
        };
        groups[group].push(row);
    }
    groups
}

// Dense native columns already share a layout. A nullable parent or an
// opaque container can hide a different set of member paths in each row.
pub(super) fn irregular(plan: &super::PolicyPlan, columns: &Columns) -> bool {
    let mut nullable = false;
    let complex = columns.iter().any(|(path, column)| {
        let validity = Bits::partial(column.validity, columns.rows);
        nullable |= validity.is_some();
        path.contains(['\\', '['])
            || path.split('.').any(str::is_empty)
            || match column.values {
                Values::Struct { .. } => true,
                Values::List {
                    child: Dictionary::Column(child),
                    ..
                } => match child.values {
                    Values::Struct { fields, len } => fields.iter().any(|(name, field)| {
                        !zen_types::path::DotPath::plain(name)
                            || Bits::partial(field.validity, len).is_some()
                    }),
                    _ => false,
                },
                Values::Any(values) => mixed(&values[..columns.rows.min(values.len())], validity),
                _ => false,
            }
    });
    if complex || !nullable {
        return complex;
    }
    // A refused member expression must only fail rows where that
    // member exists. A whole-column refusal cannot express that mask.
    if plan
        .flats()
        .any(|block| block.iteration.is_some() && block.refused().is_some())
    {
        return true;
    }
    // A missing leaf is already represented by its validity bit. Only
    // split when an enclosing record can disappear on some rows.
    let mut parents = HashMap::<&str, Vec<u64>>::default();
    for (path, column) in columns.iter() {
        let Some((parent, _)) = path.rsplit_once('.') else {
            continue;
        };
        let bits = parents
            .entry(parent)
            .or_insert_with(|| vec![0; columns.rows.div_ceil(64)]);
        match column.validity {
            None => bits.fill(u64::MAX),
            Some((valid, offset)) => {
                for (word, source) in bits
                    .iter_mut()
                    .zip(Bits::window(valid, offset, columns.rows))
                {
                    *word |= source;
                }
            }
        }
    }
    parents
        .values()
        .any(|bits| !Bits::full(bits, 0, columns.rows))
}

// Empty lists introduce no fields. Keep them in the same physical run as
// nonempty lists of a uniform shape, including variable-length list offsets.
fn mixed(values: &[Variable], validity: Option<(&[u64], usize)>) -> bool {
    let mut expected = None;
    let mut shape = Layout::default();
    let mut lists = None;
    for (row, value) in values.iter().enumerate() {
        if validity.is_some_and(|(bits, offset)| !Bits::get(bits, row + offset)) {
            continue;
        }
        let list = matches!(value, Variable::Array(_));
        if *lists.get_or_insert(list) != list {
            return true;
        }
        match value {
            Variable::Array(items) => {
                for item in items.borrow().iter() {
                    shape.0.clear();
                    shape.append(item);
                    if expected.get_or_insert_with(|| shape.0.clone()) != &shape.0 {
                        return true;
                    }
                }
            }
            Variable::Object(_) | Variable::Null => return true,
            _ => {}
        }
    }
    false
}

// Within a native schema field names and order are fixed. Only encode
// per-row variation. Opaque fields still use the full ordered object key.
impl Layout {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn column(&mut self, column: Column<'_>, row: usize) {
        let column = column.resolved();
        if !column.valid(row) {
            self.0.push(b'-');
            return;
        }
        match column.values {
            Values::Struct { fields, .. } => {
                self.0.push(b'{');
                for (_, field) in fields {
                    self.column(*field, row);
                }
                self.0.push(b'}');
            }
            Values::List { child, .. } => {
                self.0.push(b'[');
                let mut last = None;
                let (start, end) = column.range(row).unwrap_or_default();
                for item in start..end {
                    let at = self.0.len();
                    self.column(child.column(), item);
                    if last.is_some_and(|start: usize| self.0[start..at] == self.0[at..]) {
                        self.0.truncate(at);
                    } else {
                        last = Some(at);
                    }
                }
                self.0.push(b']');
            }
            Values::Dict { values, .. } => match column.code(row) {
                Some(key) => self.column(values.column(), key),
                None => self.0.push(b'n'),
            },
            Values::Any(values) => self.append(values.get(row).unwrap_or(&Variable::Null)),
            _ => self.0.push(b'v'),
        }
    }
}

pub(super) fn projectable(columns: &Columns<'_>) -> bool {
    !input::clashing(columns)
        && columns.iter().all(|(path, _)| {
            !path.contains(['[', '\\']) && path.split('.').all(zen_types::path::DotPath::plain)
        })
}

pub(super) fn selections(columns: &Columns<'_>) -> Vec<Vec<usize>> {
    // Only presence can vary for a native scalar. Hundreds of optional
    // fields under one parent often share exactly the same validity bits.
    let mut seen = ahash::HashSet::default();
    let mut varying = Vec::new();
    for (_, column) in columns.iter() {
        let column = column.resolved();
        match column.values {
            Values::Any(_) | Values::List { .. } | Values::Struct { .. } | Values::Dict { .. } => {}
            _ => {
                let Some(bits) = Bits::validity(column.validity, columns.rows) else {
                    continue;
                };
                if !seen.insert(bits) {
                    continue;
                }
            }
        }
        varying.push(column);
    }
    partition(0..columns.rows, |shape, row| {
        for column in &varying {
            shape.column(*column, row);
        }
    })
}

pub(super) struct Projection<'a> {
    rows: usize,
    fields: Vec<(Arc<str>, Leaf<'a>)>,
}

impl<'a> Projection<'a> {
    pub(super) fn new(columns: &Columns<'a>, rows: &[usize]) -> Self {
        let mut projected = Self {
            rows: rows.len(),
            fields: Vec::with_capacity(columns.len()),
        };
        for (path, column) in columns.iter() {
            projected.field(Arc::from(*path), *column, rows, columns.rows == rows.len());
        }
        projected
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn field(&mut self, path: Arc<str>, column: Column<'a>, rows: &[usize], identity: bool) {
        let column = column.resolved();
        // The partition key guarantees the same presence for every member.
        if !column.valid(rows[0]) {
            return;
        }
        match column.values {
            Values::Struct { fields, .. }
                if fields
                    .iter()
                    .all(|(name, _)| zen_types::path::DotPath::plain(name)) =>
            {
                let before = self.fields.len();
                for (name, field) in fields {
                    self.field(Arc::from(format!("{path}.{name}")), *field, rows, identity);
                }
                if self.fields.len() == before {
                    self.fields.push((
                        path,
                        Leaf::Any(rows.iter().map(|_| Variable::empty_object()).collect()),
                    ));
                }
            }
            Values::Any(_) | Values::List { .. } | Values::Struct { .. } | Values::Dict { .. } => {
                self.fields.extend(Shredder::selected(&path, column, rows));
            }
            _ => {
                let leaf = if identity {
                    Leaf::input(column, rows.len())
                } else {
                    Leaf::typed(Array::gather(&column, rows))
                };
                self.fields.push((path, leaf));
            }
        }
    }

    pub(super) fn columns(&self) -> Columns<'_> {
        self.fields.iter().fold(
            Columns::with_capacity(self.rows, self.fields.len()),
            |columns, (name, field)| columns.column(name, field.column()),
        )
    }
}
