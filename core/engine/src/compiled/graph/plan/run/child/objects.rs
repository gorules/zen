//! Expose addressed object members to the existing graph layout binder.
//! This gives a patch and the input snapshot independent field registers.
//! An ambiguous shape keeps its whole receiver and ordinary merge semantics.
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, ColumnBuilder, Field, Leaf};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Values;
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

pub(super) fn bind<'a>(fields: &mut Vec<Field<'a>>, objects: &[Arc<str>], rows: usize) {
    if rows == 0 {
        return;
    }
    let mut at = 0;
    while at < fields.len() {
        let (key, leaf, present) = &fields[at];
        if objects.iter().any(|name| name.as_ref() == key.as_str()) && Bits::full(present, 0, rows)
        {
            if let Some(children) = members(key.as_str(), leaf, present, rows) {
                Census::movement("bound object members", rows, 0);
                fields.splice(at..=at, children);
                // The first member can itself be a requested prefix.
                continue;
            }
        }
        at += 1;
    }
}

fn members<'a>(
    path: &str,
    leaf: &Leaf<'a>,
    present: &Rc<[u64]>,
    rows: usize,
) -> Option<Vec<Field<'a>>> {
    let name = |field: &str| {
        (DotPath::plain(field) && !field.starts_with('$'))
            .then(|| Symbol::from(format!("{path}.{field}").as_str()))
    };
    if let Leaf::Input(input) = leaf {
        if let Values::Struct { fields, len } = input.column.values {
            if fields.is_empty() || len != rows {
                return None;
            }
            let mut children = Vec::with_capacity(fields.len());
            for (index, (key, field)) in fields.iter().enumerate() {
                // A missing last member can make a present object empty.
                // Keep the receiver whole unless all members are present.
                if fields[..index].iter().any(|(other, _)| other == key)
                    || field.len() != rows
                    || field.resolved_validity().is_some_and(|(bits, offset)| {
                        offset.checked_add(rows).is_none() || !Bits::full(bits, offset, rows)
                    })
                {
                    return None;
                }
                children.push((name(key)?, Leaf::input(*field, rows), present.clone()));
            }
            return Some(children);
        }
    }
    // A dynamic object column is opened once, in its original field order.
    // The shape id proves all keys and positions match. Null or heterogeneous
    // receivers keep the original representation without evaluating a node.
    let Values::Any(values) = leaf.borrowed()?.values else {
        return None;
    };
    let values = values.get(..rows)?;
    let Variable::Object(first) = values.first()? else {
        return None;
    };
    let first = first.borrow();
    let (shape, _) = first.slots()?;
    if shape.keys().is_empty() {
        return None;
    }
    let mut children = shape
        .keys()
        .iter()
        .map(|key| Some((name(key.as_str())?, ColumnBuilder::with_capacity(rows))))
        .collect::<Option<Vec<_>>>()?;
    for value in values {
        let Variable::Object(map) = value else {
            return None;
        };
        let map = map.borrow();
        let (other, row) = map.slots()?;
        if shape.id() != other.id() || row.len() != children.len() {
            return None;
        }
        for ((_, column), cell) in children.iter_mut().zip(row) {
            column.push_variable(cell.clone());
        }
    }
    Some(
        children
            .into_iter()
            .map(|(key, column)| (key, Leaf::typed(column.finish()), present.clone()))
            .collect(),
    )
}
