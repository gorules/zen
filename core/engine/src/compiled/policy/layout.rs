//! Separate incompatible object layouts before building a shared policy sheet.
//! Layout includes field order (observable via keys) and the distinction between
//! a missing member, a null, a list and a record. Scalar values are never keys.
use ahash::HashMap;
use zen_expression::lane::{Bits, Columns, Dictionary, Values};
use zen_expression::Variable;

#[derive(Default)]
struct Layout(Vec<u8>);

impl Layout {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn append(&mut self, value: &Variable) {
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
            Variable::Null => self.0.push(b'n'),
            _ => self.0.push(b'v'),
        }
    }
}

pub(super) fn groups<'a>(inputs: impl Iterator<Item = &'a Variable>) -> Vec<Vec<usize>> {
    let mut layout = Layout::default();
    let mut known = HashMap::<Vec<u8>, usize>::default();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (row, input) in inputs.enumerate() {
        layout.0.clear();
        layout.append(input);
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
pub(super) fn irregular(columns: &Columns) -> bool {
    columns.iter().any(|(path, column)| {
        path.contains('\\')
            || path.split('.').any(str::is_empty)
            || Bits::partial(column.validity, columns.rows).is_some()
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
                Values::Any(values) => mixed(&values[..columns.rows.min(values.len())]),
                _ => false,
            }
    })
}

// Empty lists introduce no fields. Keep them in the same physical run as
// nonempty lists of a uniform shape, including variable-length list offsets.
fn mixed(values: &[Variable]) -> bool {
    let mut expected = None;
    let mut shape = Layout::default();
    let mut lists = None;
    for value in values {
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
