use super::records::nested::{Group, Source};
use super::{Bits, ColumnBuilder, Leaf, List, Records};
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;

pub(crate) enum Json<'c, 'a> {
    Text(Column<'c>),
    Number(Column<'c>),
    List(&'c Records<'a>, Fields<'c, 'a>),
    Items(&'c List<'a>, Box<Self>),
    Route(&'c super::views::Locations, Vec<Self>),
    Masked(&'c [u64], Box<Self>),
    Object(Fields<'c, 'a>),
    Other(&'c Leaf<'a>),
}

pub(crate) enum Fields<'c, 'a> {
    Flat(Vec<(&'c str, &'c [u64], Json<'c, 'a>)>),
    Nested(&'c [(usize, Rc<[u64]>)], Vec<(Box<str>, Json<'c, 'a>)>),
}

impl<'c, 'a> Fields<'c, 'a> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn nested(group: &'c Group<'a>) -> Self {
        let fields = group
            .members
            .iter()
            .map(|member| {
                let mut label = serde_json::to_string(&member.name).unwrap_or_default();
                label.push(':');
                let value = match &member.source {
                    Source::Field(leaf) => Json::of(leaf),
                    Source::Children(group) => Json::Object(Self::nested(group)),
                };
                (label.into_boxed_str(), value)
            })
            .collect();
        Self::Nested(&group.slots, fields)
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn write(&self, item: usize, out: &mut Vec<u8>) {
        out.push(b'{');
        let mut any = false;
        let mut emit = |label: &str, value: &Json<'_, '_>| {
            if any {
                out.push(b',');
            }
            any = true;
            out.extend_from_slice(label.as_bytes());
            value.write(item, out);
        };
        match self {
            Self::Flat(fields) => {
                for (label, present, field) in fields {
                    if Bits::get(present, item) {
                        emit(label, field);
                    }
                }
            }
            Self::Nested(slots, fields) => {
                for (index, present) in *slots {
                    if Bits::get(present, item) {
                        let (label, field) = &fields[*index];
                        emit(label, field);
                    }
                }
            }
        }
        out.push(b'}');
    }
}

impl<'c, 'a> Json<'c, 'a> {
    pub fn of(leaf: &'c Leaf<'a>) -> Self {
        if let Leaf::Object(object) = leaf {
            return Json::Object(Fields::nested(object.group()));
        }
        // Publication routes retain original masks and store every live
        // receiver as a cell. Stream their columnar siblings directly.
        // A weave that owns an occurrence must still read that occurrence.
        match leaf {
            Leaf::List(list)
                if list.has_lent_cells()
                    || list
                        .offsets
                        .last()
                        .is_some_and(|&end| end as usize > list.child.len()) =>
            {
                return Json::Other(leaf);
            }
            Leaf::List(list) => {
                return Json::Items(list, Box::new(Json::of(&list.child)));
            }
            Leaf::Masked(mask) if mask.inner.routed_container() => {
                return Json::Masked(&mask.mask, Box::new(Json::of(&mask.inner)));
            }
            Leaf::Stitched(items)
                if matches!(items.occurrences, super::Occurrences::Borrowed)
                    && leaf.routed_container() =>
            {
                let (sources, rows) = items.parts();
                return Json::Route(rows, sources.iter().map(Json::of).collect());
            }
            _ => {}
        }
        if let Some(records) = leaf.record_view() {
            let fields = if let Some(group) = records.nested() {
                Fields::nested(group)
            } else {
                let fields = records
                    .ordered_fields()
                    .iter()
                    .zip(records.labels())
                    .map(|((_, leaf, present), label)| (&**label, &**present, Json::of(leaf)))
                    .collect();
                Fields::Flat(fields)
            };
            return Json::List(records, fields);
        }
        match leaf.scalars() {
            Some((column, true)) => Json::Text(column),
            Some((column, false)) => Json::Number(column),
            None => Json::Other(leaf),
        }
    }

    pub fn write(&self, row: usize, out: &mut Vec<u8>) -> bool {
        let mark = out.len();
        let written = match self {
            Json::Text(column) => match column.valid(row) {
                false => None,
                true => column
                    .text(row)
                    .map(|text| serde_json::to_writer(&mut *out, text).is_ok()),
            },
            Json::Number(column) => match (column.valid(row), column.values) {
                (false, _) => None,
                (true, Values::Scaled { mant, scale }) if scale.get(row) == Some(&0) => {
                    mant.get(row).map(|whole| {
                        out.extend_from_slice(itoa::Buffer::new().format(*whole).as_bytes());
                        true
                    })
                }
                (true, _) => column.number(row).map(|number| {
                    serde_json::to_writer(&mut *out, &Variable::Number(number)).is_ok()
                }),
            },
            Json::List(records, fields) => records.range(row).map(|(start, end)| {
                out.push(b'[');
                for item in start..end {
                    if item > start {
                        out.push(b',');
                    }
                    if records.nulled.as_ref().is_some_and(|n| Bits::get(n, item)) {
                        out.extend_from_slice(b"null");
                        continue;
                    }
                    fields.write(item, out);
                }
                out.push(b']');
                true
            }),
            Json::Items(list, child) => list.range(row).map(|(start, end)| {
                out.push(b'[');
                if let Json::Route(rows, sources) = &**child {
                    let span = rows.span(start..end).expect("packed item span");
                    for (index, (piece, at)) in span.enumerate() {
                        if index != 0 {
                            out.push(b',');
                        }
                        sources[piece].write(at, out);
                    }
                } else {
                    for at in start..end {
                        if at != start {
                            out.push(b',');
                        }
                        child.write(at, out);
                    }
                }
                out.push(b']');
                true
            }),
            Json::Route(rows, sources) => {
                let (piece, at) = rows.at(row);
                return sources[piece].write(at, out);
            }
            Json::Masked(mask, child) if Bits::get(mask, row) => return child.write(row, out),
            Json::Masked(_, _) => None,
            Json::Object(fields) => {
                fields.write(row, out);
                Some(true)
            }
            Json::Other(leaf) => match leaf.materialize(row) {
                Variable::Null => None,
                value => Some(serde_json::to_writer(&mut *out, &value).is_ok()),
            },
        };
        match written {
            Some(true) => true,
            _ => {
                out.truncate(mark);
                match (self, written) {
                    (Json::Text(_) | Json::Number(_), Some(false) | None) if !self.null(row) => {
                        self.slow(row, out)
                    }
                    _ => {
                        out.extend_from_slice(b"null");
                        false
                    }
                }
            }
        }
    }

    fn null(&self, row: usize) -> bool {
        match self {
            Json::Text(column) | Json::Number(column) => ColumnBuilder::null_at(column, row),
            _ => true,
        }
    }

    fn slow(&self, row: usize, out: &mut Vec<u8>) -> bool {
        let value = match self {
            Json::Text(column) | Json::Number(column) => column.variable(row),
            _ => Variable::Null,
        };
        match value {
            Variable::Null => {
                out.extend_from_slice(b"null");
                false
            }
            value => serde_json::to_writer(&mut *out, &value).is_ok(),
        }
    }
}
