use crate::compiled::leaf::{Bits, Json, Leaf};
use std::sync::Arc;
use zen_expression::lane::Column;
use zen_expression::Variable;

pub struct OutputColumn<'a>(
    pub(crate) Leaf<'a>,
    std::cell::OnceCell<Option<Vec<u64>>>,
    Nulls,
);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nulls {
    Kept,
    Nested,
}

pub(crate) enum Presence {
    Values,
    Exact(Option<Vec<u64>>),
}

enum Part {
    Leaf(Box<str>, usize),
    Branch(Box<str>, Vec<Part>),
}

pub(crate) struct Layout(Option<Vec<Part>>);

impl Layout {
    pub(crate) fn new(columns: &[(Arc<str>, OutputColumn)]) -> Self {
        let paths: Vec<Vec<&str>> = columns
            .iter()
            .map(|(path, _)| path.split('.').collect())
            .collect();
        let plain = columns.iter().all(|(path, _)| !path.is_empty());
        let all: Vec<usize> = (0..paths.len()).collect();
        Layout(match plain {
            true => Self::parts(&paths, &all, 0),
            false => None,
        })
    }

    fn label(key: &str) -> Box<str> {
        let mut text = serde_json::to_string(key).unwrap_or_default();
        text.push(':');
        text.into_boxed_str()
    }

    fn parts(paths: &[Vec<&str>], items: &[usize], depth: usize) -> Option<Vec<Part>> {
        let mut parts: Vec<Part> = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        let mut start = 0;
        while start < items.len() {
            let key = *paths[items[start]].get(depth)?;
            let end = (start..items.len())
                .find(|&at| paths[items[at]].get(depth) != Some(&key))
                .unwrap_or(items.len());
            if seen.contains(&key) {
                return None;
            }
            seen.push(key);
            let group = &items[start..end];
            let leaf = group.iter().any(|&index| paths[index].len() == depth + 1);
            match (leaf, group) {
                (true, [index]) => parts.push(Part::Leaf(Self::label(key), *index)),
                (true, _) => return None,
                (false, _) => parts.push(Part::Branch(
                    Self::label(key),
                    Self::parts(paths, group, depth + 1)?,
                )),
            }
            start = end;
        }
        Some(parts)
    }

    fn fill(
        parts: &[Part],
        cells: &[Json],
        present: &[Presence],
        row: usize,
        out: &mut Vec<u8>,
    ) -> bool {
        let mut any = false;
        for part in parts {
            let mark = out.len();
            if any {
                out.push(b',');
            }
            let written = match part {
                Part::Leaf(label, index) => match &present[*index] {
                    Presence::Values => {
                        out.extend_from_slice(label.as_bytes());
                        cells[*index].write(row, out)
                    }
                    Presence::Exact(bits) => {
                        match bits.as_ref().is_none_or(|b| Bits::get(b, row)) {
                            true => {
                                out.extend_from_slice(label.as_bytes());
                                cells[*index].write(row, out);
                                true
                            }
                            false => false,
                        }
                    }
                },
                Part::Branch(label, children) => {
                    out.extend_from_slice(label.as_bytes());
                    out.push(b'{');
                    let filled = Self::fill(children, cells, present, row, out);
                    out.push(b'}');
                    filled
                }
            };
            match written {
                true => any = true,
                false => out.truncate(mark),
            }
        }
        any
    }

    pub(crate) fn cells<'c, 'a>(columns: &'c [(Arc<str>, OutputColumn<'a>)]) -> Vec<Json<'c, 'a>> {
        columns
            .iter()
            .map(|(_, column)| Json::of(&column.0))
            .collect()
    }

    pub(crate) fn presence(columns: &[(Arc<str>, OutputColumn)], rows: usize) -> Vec<Presence> {
        columns
            .iter()
            .map(|(path, column)| match column.kept(path) {
                false => Presence::Values,
                true => Presence::Exact(column.1.get_or_init(|| column.0.presence(rows)).clone()),
            })
            .collect()
    }

    pub(crate) fn write(
        &self,
        columns: &[(Arc<str>, OutputColumn)],
        cells: &[Json],
        present: &[Presence],
        row: usize,
        out: &mut Vec<u8>,
        held: &mut Variable,
    ) {
        match &self.0 {
            Some(parts) => {
                out.push(b'{');
                Self::fill(parts, cells, present, row, out);
                out.push(b'}');
            }
            None => {
                let value = OutputColumn::row(columns, row);
                let _ = serde_json::to_writer(&mut *out, &value);
                *held = value;
            }
        }
    }
}

pub struct RecordsView<'c> {
    pub offsets: &'c [i32],
    pub valid: Vec<u64>,
    pub fields: Vec<(&'c str, Column<'c>, &'c [u64])>,
}

impl<'a> OutputColumn<'a> {
    // The runtime escapes an empty segment to keep it distinct from
    // a root value. Public columns use the caller's dotted path again.
    pub(crate) fn path(key: Arc<str>) -> Arc<str> {
        if !key.contains('\\') || !key.contains('.') {
            return key;
        }
        Arc::from(
            key.split('.')
                .map(|s| if s == "\\" { "" } else { s })
                .collect::<Vec<_>>()
                .join("."),
        )
    }

    pub fn column(&self) -> Column<'_> {
        self.0.column()
    }

    pub fn records(&self) -> Option<RecordsView<'_>> {
        let records = match &self.0 {
            Leaf::Records(records) => records,
            _ => return None,
        };
        Some(RecordsView {
            offsets: records.offsets(),
            valid: records.validity().to_vec(),
            fields: records
                .fields()
                .iter()
                .zip(records.names())
                .map(|((_, leaf, present), name)| (name.as_ref(), leaf.column(), present.as_ref()))
                .collect(),
        })
    }

    pub fn get(&self, row: usize) -> Variable {
        self.0.get(row)
    }

    pub(super) fn stitch(
        parts: &[crate::compiled::ColumnarOutput<'a>],
        rows: usize,
    ) -> Option<Vec<(Arc<str>, Self)>> {
        let layout = &parts.first()?.columns;
        if !parts.iter().all(|p| {
            p.columns.len() == layout.len()
                && p.columns
                    .iter()
                    .zip(layout)
                    .all(|((key, a), (name, b))| key == name && a.2 == b.2)
        }) {
            return None;
        }
        let located: std::rc::Rc<[(usize, usize)]> = parts
            .iter()
            .enumerate()
            .flat_map(|(part, p)| (0..p.rows).map(move |row| (part, row)))
            .collect();
        let mut columns = Vec::with_capacity(layout.len());
        for (index, (key, column)) in layout.iter().enumerate() {
            let pieces: Vec<_> = parts.iter().map(|p| &p.columns[index].1).collect();
            let presence = if column.kept(key) {
                let bits: Vec<_> = pieces
                    .iter()
                    .zip(parts)
                    .map(|(c, p)| c.1.get_or_init(|| c.0.presence(p.rows)).as_deref())
                    .collect();
                bits.iter().any(Option::is_some).then(|| {
                    Bits::of(rows, |row| {
                        let (part, at) = located[row];
                        bits[part].is_none_or(|b| Bits::get(b, at))
                    })
                    .into()
                })
            } else {
                None
            };
            let leaves: Vec<_> = pieces.iter().map(|c| c.0.clone()).collect();
            let leaf = crate::compiled::leaf::Records::concatenate(&leaves, &located)
                .unwrap_or_else(|| Leaf::stitched(leaves, located.clone()));
            columns.push((
                key.clone(),
                Self::planned(leaf, presence, column.2 == Nulls::Kept),
            ));
        }
        Some(columns)
    }

    pub(crate) fn exact(leaf: Leaf<'a>) -> Self {
        OutputColumn(leaf, std::cell::OnceCell::new(), Nulls::Kept)
    }

    pub(crate) fn planned(
        leaf: Leaf<'a>,
        presence: Option<std::rc::Rc<[u64]>>,
        materialized: bool,
    ) -> Self {
        let known = std::cell::OnceCell::new();
        let nulls = if materialized {
            Nulls::Kept
        } else {
            Nulls::Nested
        };
        let _ = known.set(presence.map(|bits| bits.to_vec()));
        OutputColumn(leaf, known, nulls)
    }

    fn kept(&self, path: &str) -> bool {
        match self.2 {
            Nulls::Kept => true,
            Nulls::Nested => path.contains('.'),
        }
    }

    pub(crate) fn present(&self, row: usize) -> bool {
        if self.0.len() == 1 && self.1.get().is_none() {
            return self.0.present_at(row);
        }
        self.1
            .get_or_init(|| self.0.presence(self.0.len()))
            .as_ref()
            .is_none_or(|bits| Bits::get(bits, row))
    }

    // Both row output and scatter across different layouts must omit a
    // planned top-level null. A retained (explicit) null still has a key.
    #[inline]
    pub(super) fn visible(&self, path: &str, row: usize) -> Option<Variable> {
        let kept = self.kept(path);
        if kept && !self.present(row) {
            return None;
        }
        match self.get(row) {
            Variable::Null if !kept || path.is_empty() => None,
            value => Some(value),
        }
    }

    const WIDE: usize = 32;

    #[inline(always)]
    fn each<'c>(
        columns: &'c [(Arc<str>, OutputColumn)],
        row: usize,
        mut sink: impl FnMut(&'c str, Variable),
    ) -> Option<Variable> {
        for (path, column) in columns {
            if let Some(value) = column.visible(path, row) {
                if path.is_empty() {
                    return Some(value);
                }
                sink(path, value);
            }
        }
        None
    }

    fn parent(root: &Variable, head: &str) -> Option<Variable> {
        head.split('.')
            .try_fold(root.shallow_clone(), |var, part| match var {
                Variable::Object(object) => {
                    let mut object = object.borrow_mut();
                    if let Some(existing) = object.get_str(part) {
                        return Some(existing.shallow_clone());
                    }
                    let fresh = Variable::empty_object();
                    object.insert_str(part, fresh.shallow_clone());
                    Some(fresh)
                }
                _ => None,
            })
            .filter(|at| matches!(at, Variable::Object(_)))
    }

    pub(crate) fn row(columns: &[(Arc<str>, OutputColumn)], row: usize) -> Variable {
        if let [(path, column)] = columns {
            if path.is_empty() {
                if column.kept(path) && !column.present(row) {
                    return Variable::empty_object();
                }
                return match column.get(row) {
                    Variable::Null => Variable::empty_object(),
                    value => value,
                };
            }
        }
        if columns.len() <= Self::WIDE {
            let object = Variable::empty_object();
            let mut parent: Option<(&str, Variable)> = None;
            return Self::each(columns, row, |path, value| {
                let Some((head, last)) = path.rsplit_once('.') else {
                    parent = None;
                    object.dot_insert(path, value);
                    return;
                };
                if let Some((seen, Variable::Object(at))) = &parent {
                    if *seen == head {
                        at.borrow_mut().insert_str(last, value);
                        return;
                    }
                }
                parent = Self::parent(&object, head).map(|at| (head, at));
                if let Some((_, Variable::Object(at))) = &parent {
                    at.borrow_mut().insert_str(last, value);
                }
            })
            .unwrap_or(object);
        }
        let mut values: Vec<(&str, Variable)> = Vec::with_capacity(columns.len());
        if let Some(root) = Self::each(columns, row, |path, value| values.push((path, value))) {
            return root;
        }
        // Sibling fields share a single map, even under a dotted prefix.
        // Keep the original write order when paths cross or overlap.
        fn parent(path: &str) -> Option<&str> {
            path.rsplit_once('.').map(|(head, _)| head)
        }
        let head = values.first().and_then(|(path, _)| parent(path));
        if values.iter().all(|(path, _)| parent(path) == head) {
            let mut map = zen_types::variable::VariableMap::with_capacity(values.len());
            let offset = head.map_or(0, |prefix| prefix.len() + 1);
            for (path, value) in values {
                map.insert_str(&path[offset..], value);
            }
            let child = Variable::from_object(map);
            let Some(head) = head else { return child };
            let object = Variable::empty_object();
            object.dot_insert(head, child);
            object
        } else {
            let object = Variable::empty_object();
            for (path, value) in values {
                object.dot_insert(path, value);
            }
            object
        }
    }
}

#[test]
fn wide_rows_keep_sibling_keys_and_mixed_parent_order() {
    let mut columns = Vec::new();
    let expected = Variable::empty_object();
    for i in 0..48 {
        let path = format!("report.résumé.k{i}");
        let value = Variable::from(serde_json::json!(i));
        expected.dot_insert(&path, value.clone());
        columns.push((
            Arc::from(path),
            OutputColumn::exact(Leaf::Any(vec![value].into())),
        ));
    }
    assert_eq!(
        OutputColumn::row(&columns, 0).to_value(),
        expected.to_value()
    );
    for (path, value) in [("report.other", true), ("report.résumé.k0", false)] {
        expected.dot_insert(path, Variable::Bool(value));
        columns.push((
            Arc::from(path),
            OutputColumn::exact(Leaf::Any(vec![Variable::Bool(value)].into())),
        ));
    }
    assert_eq!(
        OutputColumn::row(&columns, 0).to_value(),
        expected.to_value()
    );
}
