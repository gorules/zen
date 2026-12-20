use crate::compiled::leaf::{Bits, Json, Leaf};
use crate::compiled::runtime::{BoundLayout, LayoutSite};
use std::sync::Arc;
use zen_expression::lane::Column;
use zen_expression::Variable;
use zen_types::path::DotPath;

pub struct OutputColumn<'a>(
    pub(crate) Leaf<'a>,
    std::cell::OnceCell<Option<Vec<u64>>>,
    Publication,
    std::cell::OnceCell<Option<Box<Leaf<'a>>>>,
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    Path { keep_null: bool },
    // The public name is "" for both a whole value and this literal
    // member. Carry the distinction with the column through reordering.
    EmptyName,
}

pub(crate) enum Presence<'a> {
    Values,
    Exact(Option<&'a [u64]>),
}

enum Part {
    Leaf(Box<str>, usize),
    Branch(Box<str>, Vec<Part>),
}

struct Paths {
    parts: Vec<Part>,
    // If a parent recurs after a sibling, its first visible child
    // determines insertion order. Only the presence bits vary by row.
    first: Vec<usize>,
}

pub(crate) struct Layout(BoundLayout<Option<Paths>>);

impl Layout {
    pub(crate) fn new(columns: &[(Arc<str>, OutputColumn)]) -> Self {
        thread_local! {
            static JSON: LayoutSite<Option<Paths>> = LayoutSite::default();
        }
        Layout(JSON.with(|site| {
            site.for_names(columns.iter().map(|(name, _)| name), || {
                crate::compiled::census::Census::domain("output paths bound", columns.len(), 0);
                if columns.iter().any(|(path, _)| path.is_empty()) {
                    return None;
                }
                let paths: Vec<Vec<&str>> = columns
                    .iter()
                    .map(|(path, _)| path.split('.').collect())
                    .collect();
                let all: Vec<usize> = (0..paths.len()).collect();
                let mut first = Vec::new();
                let parts = Self::parts(&paths, &all, 0, &mut first)?;
                // Multiple returns to a group, including a nested one,
                // can depend on the same first field. Guard it once per row.
                first.sort_unstable();
                first.dedup();
                Some(Paths { parts, first })
            })
        }))
    }

    fn label(key: &str) -> Box<str> {
        let mut text = serde_json::to_string(key).unwrap_or_default();
        text.push(':');
        text.into_boxed_str()
    }

    fn parts(
        paths: &[Vec<&str>],
        items: &[usize],
        depth: usize,
        first: &mut Vec<usize>,
    ) -> Option<Vec<Part>> {
        let mut groups = Vec::<smallvec::SmallVec<[usize; 1]>>::new();
        let mut seen = ahash::HashMap::default();
        let mut previous = None;
        for &index in items {
            let key = *paths[index].get(depth)?;
            let slot = *seen.entry(key).or_insert_with(|| {
                groups.push(smallvec::SmallVec::new());
                groups.len() - 1
            });
            let group = &mut groups[slot];
            if !group.is_empty() && previous != Some(slot) {
                first.push(group[0]);
            }
            group.push(index);
            previous = Some(slot);
        }
        let mut parts = Vec::with_capacity(groups.len());
        for group in &groups {
            let key = paths[group[0]][depth];
            let leaf = group.iter().any(|&index| paths[index].len() == depth + 1);
            match (leaf, group.as_slice()) {
                (true, [index]) => parts.push(Part::Leaf(Self::label(key), *index)),
                (true, _) => return None,
                (false, _) => parts.push(Part::Branch(
                    Self::label(key),
                    Self::parts(paths, group, depth + 1, first)?,
                )),
            }
        }
        Some(parts)
    }

    fn fill(
        parts: &[Part],
        cells: &[Json],
        present: &[Presence<'_>],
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
            .map(|(_, column)| Json::of(column.view()))
            .collect()
    }

    pub(crate) fn presence<'c>(
        columns: &'c [(Arc<str>, OutputColumn<'_>)],
        rows: usize,
    ) -> Vec<Presence<'c>> {
        columns
            .iter()
            .map(|(path, column)| match column.kept(path) {
                false => Presence::Values,
                true => {
                    Presence::Exact(column.1.get_or_init(|| column.0.presence(rows)).as_deref())
                }
            })
            .collect()
    }

    pub(crate) fn write(
        &self,
        columns: &[(Arc<str>, OutputColumn)],
        cells: &[Json],
        present: &[Presence<'_>],
        row: usize,
        out: &mut Vec<u8>,
        held: &mut Variable,
    ) {
        match &*self.0 {
            Some(paths)
                if paths.first.iter().all(|&index| match &present[index] {
                    Presence::Exact(bits) => bits.is_none_or(|bits| Bits::get(bits, row)),
                    Presence::Values => false,
                }) =>
            {
                out.push(b'{');
                Self::fill(&paths.parts, cells, present, row, out);
                out.push(b'}');
            }
            _ => {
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
    // Only runtime fields use encoded segments. Shredded output and
    // caller-edited public paths already use literal dotted names. Native
    // labels containing dots stay inside their struct at input binding.
    pub(crate) fn field(key: Arc<str>, leaf: Leaf<'a>) -> (Arc<str>, Self) {
        let mut column = Self::exact(leaf);
        if !key.contains('\\') {
            return (key, column);
        }
        if key.as_ref() == "\\" {
            column.2 = Publication::EmptyName;
        }
        let path = key
            .split('.')
            .map(DotPath::unescape)
            .collect::<Vec<_>>()
            .join(".");
        (path.into(), column)
    }

    // Keep publication proportional to the parent selection. Child routes
    // are shared by field readers and encoders only when one requests them.
    fn view(&self) -> &Leaf<'a> {
        self.3
            .get_or_init(|| self.0.joined_output().map(Box::new))
            .as_deref()
            .unwrap_or(&self.0)
    }

    pub fn column(&self) -> Column<'_> {
        self.0
            .object_column()
            .unwrap_or_else(|| self.0.materialize_column())
    }

    pub fn records(&self) -> Option<RecordsView<'_>> {
        let records = self.view().record_view()?;
        Some(RecordsView {
            offsets: records.offsets(),
            valid: records.validity().to_vec(),
            fields: records.columns(),
        })
    }

    pub fn get(&self, row: usize) -> Variable {
        self.0.materialize(row)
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
            let leaves: Vec<_> = pieces.iter().map(|c| c.view().clone()).collect();
            let leaf = crate::compiled::leaf::Records::concatenate(&leaves, &located)
                .unwrap_or_else(|| Leaf::stitched(leaves, located.clone()));
            columns.push((key.clone(), Self::bound(leaf, presence, column.2)));
        }
        Some(columns)
    }

    pub(crate) fn exact(leaf: Leaf<'a>) -> Self {
        OutputColumn(
            leaf,
            std::cell::OnceCell::new(),
            Publication::Path { keep_null: true },
            std::cell::OnceCell::new(),
        )
    }

    #[cfg(test)]
    pub(crate) fn planned(
        leaf: Leaf<'a>,
        presence: Option<std::rc::Rc<[u64]>>,
        materialized: bool,
    ) -> Self {
        Self::bound(
            leaf,
            presence,
            Publication::Path {
                keep_null: materialized,
            },
        )
    }

    fn bound(leaf: Leaf<'a>, presence: Option<std::rc::Rc<[u64]>>, mode: Publication) -> Self {
        let known = std::cell::OnceCell::new();
        let _ = known.set(presence.map(|bits| bits.to_vec()));
        OutputColumn(leaf, known, mode, std::cell::OnceCell::new())
    }

    fn whole(&self, path: &str) -> bool {
        path.is_empty() && self.2 != Publication::EmptyName
    }

    fn kept(&self, path: &str) -> bool {
        match self.2 {
            Publication::Path { keep_null } => keep_null || path.contains('.'),
            Publication::EmptyName => true,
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
            Variable::Null if !kept || self.whole(path) => None,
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
                if column.whole(path) {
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
            if column.whole(path) {
                if column.kept(path) && !column.present(row) {
                    return Variable::empty_object();
                }
                return match column.get(row) {
                    Variable::Null => Variable::empty_object(),
                    value => value,
                };
            }
        }
        crate::compiled::census::Census::domain("output row materialized", 1, 0);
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
fn a_literal_empty_name_stitches_with_itself_but_never_a_whole_value() {
    use crate::compiled::ColumnarOutput;
    use serde_json::{json, Value};
    let tile = |path: &'static str, value: Value| ColumnarOutput {
        rows: 1,
        columns: vec![OutputColumn::field(
            path.into(),
            Leaf::Any(vec![Variable::from(value)].into()),
        )],
        errors: vec![None],
        paths: Default::default(),
        traces: None,
    };
    let named = ColumnarOutput::concatenate(vec![tile("\\", json!(null)), tile("\\", json!(2))]);
    assert_eq!(named.columns.len(), 1);
    assert_eq!(named.columns[0].0.as_ref(), "");
    assert_eq!(named.row(0).to_value(), json!({"": null}));
    assert_eq!(named.row(1).to_value(), json!({"": 2}));
    let whole = tile("", json!({"value": 3}));
    let parts = vec![named, whole];
    assert!(OutputColumn::stitch(&parts, 3).is_none());
    let mixed = ColumnarOutput::concatenate(parts);
    let output = ColumnarOutput::concatenate(vec![mixed, tile("\\.child", json!(4))]);
    let mut lines = String::new();
    output.write_rows(&mut lines);
    let expected = [
        json!({"": null}),
        json!({"": 2}),
        json!({"value": 3}),
        json!({"": {"child": 4}}),
    ];
    assert_eq!(lines.lines().count(), expected.len());
    for (row, line) in lines.lines().enumerate() {
        assert_eq!(output.row(row).to_value(), expected[row]);
        assert_eq!(serde_json::from_str::<Value>(line).unwrap(), expected[row]);
    }
}

#[test]
fn output_binds_labels_without_caching_cells_or_mutable_column_order() {
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    let column = |name: &str, n: i64| {
        (
            Arc::<str>::from(name),
            OutputColumn::exact(Leaf::Any(vec![Variable::from(serde_json::json!(n))].into())),
        )
    };
    let mut columns = vec![column("out.a", 1), column("out.b", 2)];
    let render = |columns: &[(Arc<str>, OutputColumn)]| {
        let layout = Layout::new(columns);
        let mut bytes = Vec::new();
        layout.write(
            columns,
            &Layout::cells(columns),
            &Layout::presence(columns, 1),
            0,
            &mut bytes,
            &mut Variable::Null,
        );
        String::from_utf8(bytes).unwrap()
    };
    inspect::record_columns();
    assert_eq!(render(&columns), r#"{"out":{"a":1,"b":2}}"#);
    columns[0] = column("out.a", 7);
    assert_eq!(render(&columns), r#"{"out":{"a":7,"b":2}}"#);
    columns.reverse();
    assert_eq!(render(&columns), r#"{"out":{"b":2,"a":7}}"#);
    columns.reverse();
    assert_eq!(render(&columns), r#"{"out":{"a":7,"b":2}}"#);
    let events = inspect::columns();
    assert_eq!(
        events
            .iter()
            .filter(|e| **e == Domain("output paths bound", 2))
            .count(),
        2
    );
}

#[test]
fn recurring_output_groups_check_each_leading_field_once() {
    let mut columns = Vec::new();
    for i in 0..128 {
        for group in ["team.player", "probe", "team.rank"] {
            let path = format!("{group}.k{i}");
            let value = Variable::from(serde_json::json!(i));
            columns.push((
                Arc::from(path),
                OutputColumn::exact(Leaf::Any(vec![value].into())),
            ));
        }
    }
    let layout = Layout::new(&columns);
    // Both team and team.player depend on column zero.
    assert_eq!(layout.0.as_ref().unwrap().first, [0, 1, 2]);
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
