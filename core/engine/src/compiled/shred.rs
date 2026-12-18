use crate::compiled::core::list::Frame;
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::leaf::{Array, Bits, Dict, Leaf, Store};
use crate::compiled::output::OutputColumn;
use std::cell::Ref;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Dictionary, Scaled, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::variable::Shape;

pub(crate) struct Normalizer;

pub(crate) type Shredded<'a> = (Arc<str>, Leaf<'a>, Option<Rc<[u64]>>);
type Outputs<'a> = Vec<(Arc<str>, OutputColumn<'a>)>;

struct Interner {
    slots: [u8; Interner::SLOTS],
    keys: Vec<(u64, u64, usize)>,
    offsets: Vec<i32>,
    data: String,
}

struct Trie {
    path: Arc<str>,
    children: Vec<(Arc<str>, usize)>,
    index: Option<Box<ahash::HashMap<Arc<str>, usize>>>,
    column: Option<usize>,
    reordered: bool,
}

pub(crate) struct Shredder {
    rows: usize,
    nodes: Vec<Trie>,
    columns: Vec<(Arc<str>, Vec<Variable>, Vec<u64>)>,
    whole: Vec<Arc<str>>,
}

pub(crate) struct Shelved {
    rows: usize,
    fields: Vec<(Arc<str>, Leaf<'static>)>,
}

type Fields = Vec<(Arc<str>, Leaf<'static>)>;

thread_local! {
    static SPARE: std::cell::RefCell<(Fields, String)> =
        const { std::cell::RefCell::new((Vec::new(), String::new())) };
}

impl Drop for Shelved {
    fn drop(&mut self) {
        let mut fields = std::mem::take(&mut self.fields);
        if fields.capacity() > Shredder::ROW_SPARE {
            return;
        }
        fields.clear();
        let _ = SPARE.try_with(|spare| {
            if let Ok(mut spare) = spare.try_borrow_mut() {
                if spare.0.capacity() < fields.capacity() {
                    spare.0 = fields;
                }
            }
        });
    }
}

impl Shelved {
    pub(crate) fn whole(values: &[Variable]) -> Self {
        Self {
            rows: values.len(),
            fields: vec![(Arc::from(""), Leaf::Any(values.iter().cloned().collect()))],
        }
    }

    pub(crate) fn field(&self, at: usize) -> Option<&(Arc<str>, Leaf<'static>)> {
        self.fields.get(at)
    }

    pub(crate) fn columns(&self) -> zen_expression::lane::Columns<'_> {
        let mut columns =
            zen_expression::lane::Columns::with_capacity(self.rows, self.fields.len());
        for (path, leaf) in &self.fields {
            columns = columns.column(path, leaf.column());
        }
        columns
    }
}

pub(crate) struct Shred {
    pub reordered: bool,
    pub frame: Frame,
    pub fields: Vec<(Arc<str>, Array)>,
    pub hosted: Rc<[usize]>,
    pub items: Option<Rc<[u64]>>,
}

// A distinct key per record turns a linear input into a quadratic matrix.
// Use the existing whole-value path when both the allocation and the
// amplification over the observed record width are large.
fn too_sparse(rows: usize, columns: usize, width: usize) -> bool {
    columns > width.max(1).saturating_mul(16) && rows.saturating_mul(columns) > (1 << 20)
}

impl Shredder {
    pub(crate) fn new(rows: usize) -> Self {
        Self {
            rows,
            nodes: vec![Trie {
                path: Arc::from(""),
                children: Vec::new(),
                index: None,
                column: None,
                reordered: false,
            }],
            columns: Vec::new(),
            whole: Vec::new(),
        }
    }

    fn child(&mut self, node: usize, key: &str) -> usize {
        // Keep iteration in first-seen order. Avoid scanning all earlier
        // siblings on every row when a record has many fields.
        let parent = &mut self.nodes[node];
        let known = if parent.children.len() < 32 {
            parent
                .children
                .iter()
                .find(|(k, _)| k.as_ref() == key)
                .map(|(_, at)| *at)
        } else {
            parent
                .index
                .get_or_insert_with(|| Box::new(parent.children.iter().cloned().collect()))
                .get(key)
                .copied()
        };
        if let Some(at) = known {
            return at;
        }
        let path: Arc<str> = match self.nodes[node].path.is_empty() {
            true => Arc::from(key),
            false => Arc::from(format!("{}.{key}", self.nodes[node].path)),
        };
        self.nodes.push(Trie {
            path,
            children: Vec::new(),
            index: None,
            column: None,
            reordered: false,
        });
        let at = self.nodes.len() - 1;
        let key = Arc::<str>::from(key);
        if let Some(index) = &mut self.nodes[node].index {
            index.insert(key.clone(), at);
        }
        self.nodes[node].children.push((key, at));
        at
    }

    fn put(&mut self, node: usize, row: usize, value: Variable) {
        let column = match self.nodes[node].column {
            Some(column) => column,
            None => {
                self.columns.push((
                    self.nodes[node].path.clone(),
                    vec![Variable::Null; self.rows],
                    vec![0u64; self.rows.div_ceil(64)],
                ));
                self.nodes[node].column = Some(self.columns.len() - 1);
                self.columns.len() - 1
            }
        };
        let (_, values, present) = &mut self.columns[column];
        values[row] = value;
        Bits::set(present, row, true);
    }

    pub(crate) fn rows(inputs: &[Variable]) -> Shelved {
        let mut shredder = Self::new(inputs.len());
        let mut widest = 0;
        for (row, input) in inputs.iter().enumerate() {
            if matches!(input, Variable::Null) {
                return Shelved::whole(inputs);
            }
            let start = shredder.columns.len();
            shredder.kept(input, 0, row);
            widest = widest.max(shredder.columns.len() - start);
            if too_sparse(inputs.len(), shredder.columns.len(), widest) {
                return Shelved::whole(inputs);
            }
        }
        // Empty roots are implicit only in a field layout. Once a row needs a
        // whole value, missing root slots must retain the original objects.
        if let Some(column) = shredder.nodes[0].column {
            if !Bits::full(&shredder.columns[column].2, 0, inputs.len()) {
                return Shelved::whole(inputs);
            }
        }
        let clashing = shredder
            .nodes
            .iter()
            .filter(|node| node.column.is_some() && !node.children.is_empty())
            .map(|node| node.path.clone())
            .collect();
        Self::shelved(inputs, shredder, clashing)
    }

    pub(crate) fn layered(inputs: &[Variable]) -> Shelved {
        let rows = inputs.len();
        let mut shredder = Self::new(rows);
        for (row, input) in inputs.iter().enumerate() {
            shredder.kept(input, 0, row);
        }
        Shelved {
            rows,
            fields: shredder.fields(),
        }
    }

    /// Repack only an opaque field. Sibling columns stay native.
    pub(crate) fn selected<'a>(
        path: &str,
        source: Column<'_>,
        rows: &[usize],
    ) -> Vec<(Arc<str>, Leaf<'a>)> {
        let mut shredder = Self::new(rows.len());
        let node = shredder.path(path);
        for (local, &row) in rows.iter().enumerate() {
            shredder.kept(&source.variable(row).deep_clone(), node, local);
        }
        shredder.fields()
    }

    fn path(&mut self, path: &str) -> usize {
        path.split('.')
            .fold(0, |parent, key| self.child(parent, key))
    }

    fn fields<'a>(self) -> Vec<(Arc<str>, Leaf<'a>)> {
        let rows = self.rows;
        let mut columns: Vec<Option<_>> = self.columns.into_iter().map(Some).collect();
        self.nodes
            .iter()
            .filter_map(|node| columns[node.column?].take())
            .map(|(path, values, present)| {
                let leaf = Self::field(&path, values, present, rows);
                (path, leaf)
            })
            .collect()
    }

    fn field<'a>(
        path: &Arc<str>,
        values: Vec<Variable>,
        present: Vec<u64>,
        rows: usize,
    ) -> Leaf<'a> {
        let vacant = values
            .iter()
            .enumerate()
            .any(|(row, value)| Bits::get(&present, row) && Self::vacant(value));
        match vacant {
            true => Leaf::masked(Leaf::Any(values.into()), &present.into()),
            false => {
                let mut field = FieldBuilder::new(path.clone(), 0, false);
                for (row, value) in values.iter().enumerate() {
                    match Bits::get(&present, row) {
                        true => field.push(value, rows),
                        false => field.missing(),
                    }
                }
                Leaf::typed(field.array().1)
            }
        }
    }

    fn shelved(inputs: &[Variable], mut shredder: Self, clashing: Vec<Arc<str>>) -> Shelved {
        let rows = inputs.len();
        if !clashing.is_empty() {
            shredder = Self::new(rows);
            shredder.whole = clashing;
            for (row, input) in inputs.iter().enumerate() {
                shredder.kept(input, 0, row);
            }
        }
        if shredder.nodes.iter().any(|node| node.reordered) && !shredder.order_columns(inputs) {
            return Shelved::whole(inputs);
        }
        let fields = shredder
            .columns
            .into_iter()
            .map(|(path, values, present)| {
                let leaf = Self::field(&path, values, present, rows);
                (path, leaf)
            })
            .collect();
        Shelved { rows, fields }
    }

    // Sparse rows can introduce a field between two previously seen keys.
    // Keep typed columns whenever a shared field order exists. Only conflicting
    // orders (e.g. both [a, b] and [b, a]) require per-row objects.
    fn order_columns(&mut self, inputs: &[Variable]) -> bool {
        for node in self.nodes.iter_mut().filter(|node| node.reordered) {
            let keys: ahash::HashMap<_, _> = node
                .children
                .iter()
                .map(|(key, at)| (key.as_ref(), *at))
                .collect();
            let mut order = petgraph::graphmap::DiGraphMap::<usize, ()>::new();
            for input in inputs {
                let value = if node.path.is_empty() {
                    Some(input.clone())
                } else {
                    input.dot(&node.path)
                };
                let Some(Variable::Object(map)) = value else {
                    continue;
                };
                let mut previous = None;
                for (key, _) in map.borrow().iter() {
                    let Some(&at) = keys.get(key.as_str()) else {
                        return false;
                    };
                    order.add_node(at);
                    if let Some(from) = previous {
                        order.add_edge(from, at, ());
                    }
                    previous = Some(at);
                }
            }
            let Ok(sorted) = petgraph::algo::toposort(&order, None) else {
                return false;
            };
            let positions: ahash::HashMap<_, _> = sorted
                .into_iter()
                .enumerate()
                .map(|(rank, at)| (at, rank))
                .collect();
            node.children.sort_by_key(|(_, at)| positions[at]);
        }
        let mut stack = vec![0];
        let mut rank = vec![0; self.columns.len()];
        let mut next = 0;
        while let Some(at) = stack.pop() {
            let node = &self.nodes[at];
            if let Some(column) = node.column {
                rank[column] = next;
                next += 1;
            }
            stack.extend(node.children.iter().rev().map(|(_, child)| *child));
        }
        for i in 0..rank.len() {
            while rank[i] != i {
                let j = rank[i];
                self.columns.swap(i, j);
                rank.swap(i, j);
            }
        }
        true
    }

    pub(crate) fn single(input: &Variable, seen: &[Arc<str>]) -> (Shelved, Vec<Arc<str>>) {
        match input {
            Variable::Null => (Shelved::whole(std::slice::from_ref(input)), Vec::new()),
            _ => Self::one(input, seen, true),
        }
    }

    pub(crate) fn row(input: &Variable) -> Shelved {
        let mut present: Option<Rc<[u64]>> = None;
        let (mut fields, mut path) = SPARE
            .try_with(|spare| {
                spare
                    .try_borrow_mut()
                    .map(|mut spare| (std::mem::take(&mut spare.0), std::mem::take(&mut spare.1)))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        if fields.capacity() == 0 {
            fields.reserve(Self::ROW_FIELDS);
        }
        path.clear();
        if path.capacity() == 0 {
            path.reserve(Self::ROW_PATH);
        }
        Self::flat(
            input,
            &mut path,
            true,
            &mut |path: &str, value: Variable| {
                fields.push((Arc::from(path), Self::lone(value, &mut present)));
            },
        );
        let _ = SPARE.try_with(|spare| {
            if let Ok(mut spare) = spare.try_borrow_mut() {
                if path.capacity() <= Self::ROW_SPARE * 8 {
                    spare.1 = path;
                }
            }
        });
        Shelved { rows: 1, fields }
    }

    const ROW_FIELDS: usize = 16;
    const ROW_PATH: usize = 64;
    const ROW_SPARE: usize = 256;

    fn lone(value: Variable, present: &mut Option<Rc<[u64]>>) -> Leaf<'static> {
        match Self::vacant(&value) {
            true => Leaf::masked(
                Leaf::Any(Rc::from([value])),
                present.get_or_insert_with(|| Rc::from([1u64])),
            ),
            false => Leaf::Any(Rc::from([value])),
        }
    }

    fn one(input: &Variable, seen: &[Arc<str>], learn: bool) -> (Shelved, Vec<Arc<str>>) {
        let mut found: Vec<Option<Variable>> = vec![None; seen.len()];
        let mut added: Vec<(Arc<str>, Variable)> = Vec::new();
        let mut index: Option<ahash::HashMap<&str, usize>> = None;
        let mut cursor = 0;
        let mut ordered = true;
        let mut path = String::new();
        Self::flat(
            input,
            &mut path,
            true,
            &mut |path: &str, value: Variable| {
                let at = match seen.get(cursor).is_some_and(|known| known.as_ref() == path) {
                    true => Some(cursor),
                    false => index
                        .get_or_insert_with(|| {
                            seen.iter()
                                .enumerate()
                                .map(|(at, known)| (known.as_ref(), at))
                                .collect()
                        })
                        .get(path)
                        .copied(),
                };
                match at {
                    Some(at) => {
                        ordered &= at >= cursor && added.is_empty();
                        found[at] = Some(value);
                        cursor = at + 1;
                    }
                    None => added.push((Arc::from(path), value)),
                }
            },
        );
        // A learned layout can supply absent columns, but its order must not
        // change the arrays returned by keys() and values() for this row.
        let mixed = !added.is_empty() && found.iter().any(Option::is_none);
        if !ordered || (mixed && (added.len() > 1 || found.iter().any(Option::is_some))) {
            return (Self::row(input), Vec::new());
        }
        let mut present: Option<Rc<[u64]>> = None;
        let clashes = |known: &str| added.iter().any(|(path, _)| Self::overlap(known, path));
        let mut leaf = |value: Variable| Self::lone(value, &mut present);
        let mut fields = Vec::with_capacity(seen.len() + added.len());
        let mut vacant: Option<Leaf<'static>> = None;
        for (known, value) in seen.iter().zip(found) {
            let leaf = match value {
                Some(value) => leaf(value),
                None if !added.is_empty() && clashes(known) => continue,
                None => vacant
                    .get_or_insert_with(|| {
                        Leaf::masked(Leaf::Any(Rc::from([Variable::Null])), &Rc::from([0u64]))
                    })
                    .clone(),
            };
            fields.push((known.clone(), leaf));
        }
        let mut fresh = Vec::with_capacity(if learn { added.len() } else { 0 });
        for (path, value) in added {
            if learn && !path.is_empty() && !seen.iter().any(|known| Self::overlap(known, &path)) {
                fresh.push(path.clone());
            }
            fields.push((path, leaf(value)));
        }
        (Shelved { rows: 1, fields }, fresh)
    }

    fn overlap(a: &str, b: &str) -> bool {
        if a.is_empty() || b.is_empty() {
            return true;
        }
        let (short, long) = match a.len() < b.len() {
            true => (a, b),
            false => (b, a),
        };
        long.len() > short.len() && long.starts_with(short) && long.as_bytes()[short.len()] == b'.'
    }

    fn flat(value: &Variable, path: &mut String, root: bool, out: &mut impl FnMut(&str, Variable)) {
        match value {
            Variable::Object(map) => {
                let map = map.borrow();
                if (map.is_empty() && !root) || map.iter().any(|(key, _)| !DotPath::plain(key)) {
                    out(path, value.clone());
                    return;
                }
                let base = path.len();
                for (key, child) in map.iter() {
                    if base > 0 {
                        path.push('.');
                    }
                    path.push_str(key);
                    Self::flat(child, path, false, out);
                    path.truncate(base);
                }
            }
            Variable::Null if root => {}
            other => out(path, other.clone()),
        }
    }

    fn vacant(value: &Variable) -> bool {
        match value {
            Variable::Null => true,
            Variable::Object(map) => map.borrow().is_empty(),
            _ => false,
        }
    }

    pub(crate) fn kept(&mut self, value: &Variable, node: usize, row: usize) {
        match value {
            Variable::Object(map) => {
                let map = map.borrow();
                if (map.is_empty() && node != 0)
                    || map.iter().any(|(key, _)| !DotPath::plain(key))
                    || (!self.whole.is_empty() && self.whole.contains(&self.nodes[node].path))
                {
                    self.put(node, row, value.clone());
                    return;
                }
                // Trie indices increase in order of first occurrence.
                let mut previous = 0;
                for (key, child) in map.iter() {
                    let at = self.child(node, key);
                    if at < previous {
                        self.nodes[node].reordered = true;
                    }
                    previous = at;
                    self.kept(child, at, row);
                }
            }
            Variable::Null if node == 0 => {}
            other => self.put(node, row, other.clone()),
        }
    }

    pub(crate) fn results<'a, T, E>(
        results: Vec<Result<T, E>>,
        output: impl Fn(&T) -> &Variable,
    ) -> (Outputs<'a>, Vec<Option<E>>) {
        let mut shredder = Self::new(results.len());
        let errors = results
            .into_iter()
            .enumerate()
            .map(|(row, result)| match result {
                Ok(value) => {
                    shredder.kept(output(&value), 0, row);
                    None
                }
                Err(error) => Some(error),
            })
            .collect();
        (shredder.exact(), errors)
    }

    /// Scatter a policy selection without rebuilding an object for every row.
    /// Index writes preserve explicit nulls separately from inactive slots.
    pub(crate) fn scatter(&mut self, output: &crate::ColumnarOutput<'_>, rows: &[usize]) {
        debug_assert_eq!(rows.len(), output.rows);
        if output
            .columns
            .iter()
            .any(|(path, _)| path.is_empty() || path.contains(['[', '\\']))
        {
            for (at, &row) in rows.iter().enumerate() {
                if output.errors.get(at).is_none_or(Option::is_none) {
                    self.kept(&output.row(at), 0, row);
                }
            }
            return;
        }
        for (path, field) in &output.columns {
            let node = self.path(path);
            for (at, &row) in rows.iter().enumerate() {
                if output.errors.get(at).is_none_or(Option::is_none) {
                    if let Some(value) = field.visible(path, at) {
                        self.kept(&value, node, row);
                    }
                }
            }
        }
    }

    pub(crate) fn exact_leaves<'a>(self) -> Vec<Shredded<'a>> {
        let rows = self.rows;
        self.columns
            .into_iter()
            .map(|(path, values, present)| {
                let mut field = FieldBuilder::new(path.clone(), 0, false);
                for (row, value) in values.iter().enumerate() {
                    match Bits::get(&present, row) && !matches!(value, Variable::Null) {
                        true => field.push(value, rows),
                        false => field.missing(),
                    }
                }
                (path, Leaf::typed(field.array().1), Some(present.into()))
            })
            .collect()
    }

    pub(crate) fn exact<'a>(self) -> Outputs<'a> {
        self.exact_leaves()
            .into_iter()
            .map(|(path, leaf, present)| {
                let leaf = match present {
                    Some(present) => Leaf::masked(leaf, &present),
                    None => leaf,
                };
                (path, OutputColumn::exact(leaf))
            })
            .collect()
    }
}

impl Normalizer {
    pub(crate) fn input<'a>(column: Column<'a>, rows: usize) -> Leaf<'a> {
        Self::source_dates(column, rows)
            .unwrap_or_else(|| Leaf::input(Self::validated(column, rows), rows))
    }

    // A schema belongs to the decision that declared it. At the next
    // decision boundary, expose the original text of converted dates.
    // Existing external inputs have already passed through input().
    pub(crate) fn child<'a>(leaf: Leaf<'a>) -> Leaf<'a> {
        match &leaf {
            Leaf::Any(_) | Leaf::Typed(_) => {
                if let Some(converted) = Self::source_dates(leaf.column(), leaf.len()) {
                    return converted;
                }
            }
            Leaf::Masked(masked) => {
                let (value, bits) = masked.parts();
                let input = Self::child(value.clone());
                if !input.same(value) {
                    return Leaf::masked(input, bits);
                }
            }
            _ => {}
        }
        leaf
    }

    fn source_dates<'a>(column: Column<'_>, rows: usize) -> Option<Leaf<'a>> {
        let dated = DeclaredDates::dated;
        let nested = match column.values {
            Values::Any(values) => values.iter().take(rows).any(dated),
            Values::List {
                child: Dictionary::Any(values),
                ..
            }
            | Values::Dict {
                values: Dictionary::Any(values),
                ..
            } => values.iter().any(dated),
            Values::List {
                child: Dictionary::Column(child),
                ..
            }
            | Values::Dict {
                values: Dictionary::Column(child),
                ..
            } => {
                // The descriptor can contain unselected items. Inspect logical
                // rows only after finding a possible source-text date.
                Self::has_source(child) && (0..rows).any(|row| dated(&column.variable(row)))
            }
            _ => false,
        };
        match nested {
            true => Some(Leaf::Any(
                (0..rows)
                    .map(|row| {
                        let value = column.variable(row);
                        DeclaredDates::prepare(&value, None, zen_expression::context::Timezone::UTC)
                            .unwrap_or(value)
                    })
                    .collect(),
            )),
            false => None,
        }
    }

    // Only dynamic leaves can retain a date's original spelling. Looking
    // through the physical schema avoids reconstructing every nested array
    // or record merely to decide whether a conversion could be necessary.
    fn has_source(root: &Column<'_>) -> bool {
        let mut pending: smallvec::SmallVec<[&Column<'_>; 8]> = smallvec::smallvec![root];
        while let Some(column) = pending.pop() {
            match column.values {
                Values::Struct { fields, .. } => {
                    pending.extend(fields.iter().map(|(_, field)| field))
                }
                Values::List {
                    child: Dictionary::Column(next),
                    ..
                }
                | Values::Dict {
                    values: Dictionary::Column(next),
                    ..
                } => pending.push(next),
                Values::Any(values)
                | Values::List {
                    child: Dictionary::Any(values),
                    ..
                }
                | Values::Dict {
                    values: Dictionary::Any(values),
                    ..
                } if values.iter().any(DeclaredDates::dated) => return true,
                _ => {}
            }
        }
        false
    }

    fn validated<'a>(column: Column<'a>, rows: usize) -> Column<'a> {
        let Values::Utf8 { offsets, data } = column.values else {
            return column;
        };
        let text = offsets
            .get(rows)
            .and_then(|&end| usize::try_from(end).ok())
            .and_then(|end| data.get(..end))
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        match text {
            Some(data) => Column {
                values: Values::Text { offsets, data },
                validity: column.validity,
            },
            None => column,
        }
    }

    pub(crate) fn lean<'a>(column: Column<'a>, rows: usize) -> Leaf<'a> {
        let column = Self::validated(column, rows);
        let validity = Bits::partial(column.validity, rows);
        let column = Column { validity, ..column };
        let unpacked = match column.values {
            Values::Dec(values) => values.get(..rows).and_then(Store::unpacked),
            _ => None,
        };
        match unpacked {
            Some(store) => Leaf::typed(Array::parts(
                store,
                validity.map(|(bits, offset)| Bits::window(bits, offset, rows)),
                rows,
            )),
            None => Leaf::input(column, rows),
        }
    }
}

impl Interner {
    const SLOTS: usize = 128;
    const LIMIT: usize = 64;
    const SAMPLE: usize = 64;
    const SAMPLED: usize = 16;

    #[inline]
    fn slot((low, high, len): (u64, u64, usize)) -> usize {
        let hash = (low ^ high.rotate_left(29) ^ (len as u64).rotate_right(8))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (hash >> 57) as usize
    }

    fn new() -> Self {
        Self {
            slots: [u8::MAX; Interner::SLOTS],
            keys: Vec::new(),
            offsets: vec![0],
            data: String::new(),
        }
    }

    #[inline(always)]
    fn key(bytes: &[u8]) -> (u64, u64, usize) {
        let len = bytes.len();
        let at = |lo: usize| {
            bytes
                .get(lo..)
                .and_then(<[u8]>::first_chunk::<8>)
                .map_or(0, |word| u64::from_le_bytes(*word))
        };
        let half = |lo: usize| {
            bytes
                .get(lo..)
                .and_then(<[u8]>::first_chunk::<4>)
                .map_or(0, |word| u64::from(u32::from_le_bytes(*word)))
        };
        let byte = |lo: usize| bytes.get(lo).map_or(0, |&byte| u64::from(byte));
        let words = match len {
            0 => (0, 0),
            1..=3 => (byte(0) | byte(len / 2) << 8 | byte(len - 1) << 16, 0),
            4..=8 => (half(0) | half(len - 4) << 32, 0),
            9..=16 => (at(0), at(len - 8)),
            _ => (at(0), at(8)),
        };
        (words.0, words.1, len)
    }

    fn text(&self, code: i32) -> &str {
        let at = usize::try_from(code).unwrap_or(usize::MAX);
        let range = self
            .offsets
            .get(at)
            .zip(self.offsets.get(at.wrapping_add(1)));
        range
            .and_then(|(&lo, &hi)| {
                self.data
                    .get(usize::try_from(lo).ok()?..usize::try_from(hi).ok()?)
            })
            .unwrap_or_default()
    }

    #[inline(always)]
    fn found(&self, text: &str) -> Option<i32> {
        let key = Self::key(text.as_bytes());
        let mut slot = Interner::slot(key);
        loop {
            let at = self.slots[slot];
            let code = i32::from(at);
            match self.keys.get(usize::from(at)) {
                None => return None,
                Some(known) if *known == key && (key.2 <= 16 || self.text(code) == text) => {
                    return Some(code)
                }
                Some(_) => slot = (slot + 1) % Interner::SLOTS,
            }
        }
    }

    fn code(&mut self, text: &str) -> Option<i32> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let key = Self::key(bytes);
        let mut slot = Interner::slot(key);
        loop {
            match self.slots[slot] {
                u8::MAX => {
                    if self.keys.len() >= Interner::LIMIT {
                        return None;
                    }
                    let code = i32::try_from(self.keys.len()).ok()?;
                    let end = i32::try_from(self.data.len() + len).ok()?;
                    self.slots[slot] = self.keys.len() as u8;
                    self.keys.push(key);
                    self.data.push_str(text);
                    self.offsets.push(end);
                    return Some(code);
                }
                at => {
                    let code = i32::from(at);
                    if self.keys[usize::from(at)] == key && (len <= 16 || self.text(code) == text) {
                        return Some(code);
                    }
                    slot = (slot + 1) % Interner::SLOTS;
                }
            }
        }
    }

    fn dict(self) -> Dict {
        Dict::Text {
            offsets: self.offsets,
            data: self.data,
        }
    }
}

enum Cells {
    Empty,
    Scaled {
        mant: Vec<i64>,
        scale: Vec<u8>,
    },
    Text {
        offsets: Vec<i32>,
        data: String,
    },
    Coded {
        codes: Vec<i32>,
        words: Interner,
        bytes: usize,
    },
    Bool(Vec<u64>),
    Any(Vec<Variable>),
}

struct FieldBuilder {
    name: Arc<str>,
    coded: bool,
    cells: Cells,
    gaps: Option<Vec<u64>>,
    len: usize,
}

impl FieldBuilder {
    fn new(name: Arc<str>, len: usize, coded: bool) -> Self {
        let mut field = Self {
            name,
            coded,
            cells: Cells::Empty,
            gaps: None,
            len: 0,
        };
        (0..len).for_each(|_| field.missing());
        field
    }

    #[inline]
    fn bit(&mut self, on: bool) {
        let len = self.len;
        let gaps = match (&mut self.gaps, on) {
            (None, true) => return,
            (Some(gaps), _) => gaps,
            (gaps @ None, false) => gaps.insert(Bits::ones(len)),
        };
        if len & 63 == 0 {
            gaps.push(0);
        }
        if on {
            Bits::set(gaps, len, true);
        }
    }

    fn present(&self, at: usize) -> bool {
        self.gaps.as_ref().is_none_or(|gaps| Bits::get(gaps, at))
    }

    fn missing(&mut self) {
        self.bit(false);
        match &mut self.cells {
            Cells::Empty | Cells::Bool(_) => {}
            Cells::Scaled { mant, scale } => {
                mant.push(0);
                scale.push(0);
            }
            Cells::Text { offsets, data } => offsets.push(data.len() as i32),
            Cells::Coded { .. } => {
                self.text("");
            }
            Cells::Any(values) => values.push(Variable::Null),
        }
        self.len += 1;
    }

    #[inline]
    fn text(&mut self, text: &str) -> bool {
        match &mut self.cells {
            Cells::Coded {
                codes,
                words,
                bytes,
            } => {
                let end = bytes
                    .checked_add(text.len())
                    .filter(|&end| i32::try_from(end).is_ok());
                if let Some((end, code)) = end
                    .zip(words.found(text))
                    .filter(|_| codes.len() != Interner::SAMPLE)
                {
                    codes.push(code);
                    *bytes = end;
                    return true;
                }
                self.spell(text)
            }
            Cells::Text { offsets, data } => Self::spelt(offsets, data, text),
            _ => false,
        }
    }

    #[inline]
    fn spelt(offsets: &mut Vec<i32>, data: &mut String, text: &str) -> bool {
        match i32::try_from(data.len() + text.len()) {
            Ok(end) => {
                data.push_str(text);
                offsets.push(end);
                true
            }
            Err(_) => false,
        }
    }

    #[cold]
    #[inline(never)]
    fn spell(&mut self, text: &str) -> bool {
        if let Cells::Coded {
            codes,
            words,
            bytes,
        } = &mut self.cells
        {
            let Some(end) = bytes
                .checked_add(text.len())
                .filter(|&end| i32::try_from(end).is_ok())
            else {
                return false;
            };
            let sampled = codes.len() != Interner::SAMPLE || words.keys.len() <= Interner::SAMPLED;
            if let Some(code) = sampled.then(|| words.code(text)).flatten() {
                codes.push(code);
                *bytes = end;
                return true;
            }
            self.cells = self.spelled();
        }
        match &mut self.cells {
            Cells::Text { offsets, data } => Self::spelt(offsets, data, text),
            _ => false,
        }
    }

    fn spelled(&self) -> Cells {
        let Cells::Coded {
            codes,
            words,
            bytes,
        } = &self.cells
        else {
            return Cells::Empty;
        };
        let mut offsets = Vec::with_capacity(codes.capacity() + 1);
        let mut data = String::with_capacity(*bytes);
        offsets.push(0);
        for &code in codes {
            data.push_str(words.text(code));
            offsets.push(data.len() as i32);
        }
        Cells::Text { offsets, data }
    }

    fn variables(&self) -> Vec<Variable> {
        let mut values = Vec::with_capacity(self.len + 1);
        for at in 0..self.len {
            let value = match (&self.cells, self.present(at)) {
                (_, false) | (Cells::Empty, _) => Variable::Null,
                (Cells::Scaled { mant, scale }, true) => {
                    Variable::Number(rust_decimal::Decimal::new(mant[at], u32::from(scale[at])))
                }
                (Cells::Text { offsets, data }, true) => {
                    Variable::String(data[offsets[at] as usize..offsets[at + 1] as usize].into())
                }
                (Cells::Coded { codes, words, .. }, true) => {
                    Variable::String(words.text(codes[at]).into())
                }
                (Cells::Bool(bits), true) => Variable::Bool(Bits::get(bits, at)),
                (Cells::Any(values), true) => values[at].clone(),
            };
            values.push(value);
        }
        values
    }

    fn start(&mut self, value: &Variable, capacity: usize) {
        let len = self.len;
        self.cells = match value {
            Variable::Number(n) if Scaled::parts(n).is_some() => {
                let (mut mant, mut scale) =
                    (Vec::with_capacity(capacity), Vec::with_capacity(capacity));
                mant.resize(len, 0);
                scale.resize(len, 0);
                Cells::Scaled { mant, scale }
            }
            Variable::String(_) if self.coded => Cells::Coded {
                codes: Vec::with_capacity(capacity),
                words: Interner::new(),
                bytes: 0,
            },
            Variable::String(_) => {
                let mut offsets = Vec::with_capacity(capacity + 1);
                offsets.resize(len + 1, 0);
                Cells::Text {
                    offsets,
                    data: String::new(),
                }
            }
            Variable::Bool(_) => Cells::Bool(Vec::with_capacity(capacity.div_ceil(64))),
            _ => {
                let mut values = Vec::with_capacity(capacity);
                values.resize(len, Variable::Null);
                Cells::Any(values)
            }
        };
        if matches!(self.cells, Cells::Coded { .. }) {
            (0..len).for_each(|_| {
                self.text("");
            });
        }
    }

    #[inline(always)]
    fn push(&mut self, value: &Variable, capacity: usize) {
        if matches!(self.cells, Cells::Empty) {
            self.start(value, capacity);
        }
        let len = self.len;
        let fits = match (&mut self.cells, value) {
            (Cells::Scaled { mant, scale }, Variable::Number(n)) => match Scaled::parts(n) {
                Some((m, s)) => {
                    mant.push(m);
                    scale.push(s);
                    true
                }
                None => false,
            },
            (Cells::Text { .. } | Cells::Coded { .. }, Variable::String(text)) => self.text(text),
            (Cells::Bool(bits), Variable::Bool(on)) => {
                let words = (len + 1).div_ceil(64);
                if bits.len() < words {
                    bits.resize(words, 0);
                }
                Bits::set(bits, len, *on);
                true
            }
            (Cells::Any(values), value) => {
                values.push(value.clone());
                true
            }
            _ => false,
        };
        if !fits {
            let mut values = self.variables();
            values.push(value.clone());
            self.cells = Cells::Any(values);
        }
        self.bit(true);
        self.len += 1;
    }

    fn run<'v>(
        &mut self,
        mut values: impl Iterator<Item = &'v Variable>,
        capacity: usize,
        nulls: bool,
    ) {
        while let Some(value) = self.quick(&mut values) {
            match (nulls, value) {
                (true, Variable::Null) => self.missing(),
                _ => self.push(value, capacity),
            }
        }
    }

    #[inline]
    fn quick<'v>(
        &mut self,
        values: &mut impl Iterator<Item = &'v Variable>,
    ) -> Option<&'v Variable> {
        if self.gaps.is_some() {
            return values.next();
        }
        let len = self.len;
        let mut taken = 0;
        let stray = match &mut self.cells {
            Cells::Scaled { mant, scale } => values.find(|value| {
                let part = match value {
                    Variable::Number(n) => Scaled::parts(n),
                    _ => None,
                };
                part.inspect(|&(m, s)| {
                    mant.push(m);
                    scale.push(s);
                    taken += 1;
                })
                .is_none()
            }),
            Cells::Bool(bits) => values.find(|value| {
                let Variable::Bool(on) = value else {
                    return true;
                };
                let at = len + taken;
                let words = (at + 1).div_ceil(64);
                if bits.len() < words {
                    bits.resize(words, 0);
                }
                Bits::set(bits, at, *on);
                taken += 1;
                false
            }),
            Cells::Coded {
                codes,
                words,
                bytes,
            } => values.find(|value| {
                let Variable::String(text) = value else {
                    return true;
                };
                let end = bytes
                    .checked_add(text.len())
                    .filter(|&end| i32::try_from(end).is_ok());
                match end
                    .zip(words.found(text))
                    .filter(|_| codes.len() != Interner::SAMPLE)
                {
                    Some((end, code)) => {
                        codes.push(code);
                        *bytes = end;
                        taken += 1;
                        false
                    }
                    None => true,
                }
            }),
            _ => values.next(),
        };
        self.len += taken;
        stray
    }

    fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        let mut values = self.variables();
        values.truncate(len);
        self.cells = Cells::Any(values);
        if let Some(gaps) = &mut self.gaps {
            gaps.truncate(len.div_ceil(64));
            Bits::trim(gaps, len);
        }
        self.len = len;
    }

    fn array(self) -> (Arc<str>, Array) {
        let len = self.len;
        let valid = self.gaps.filter(|gaps| !Bits::full(gaps, 0, len));
        let store = match self.cells {
            Cells::Empty => Store::Any(vec![Variable::Null; len]),
            Cells::Scaled { mant, scale } => Store::Scaled { mant, scale },
            Cells::Text { offsets, data } => Store::Text { offsets, data },
            Cells::Coded { codes, words, .. } => Store::Coded {
                codes: codes.into(),
                dict: Rc::new(words.dict()),
            },
            Cells::Bool(mut bits) => {
                bits.resize(len.div_ceil(64), 0);
                Store::Bool(bits)
            }
            Cells::Any(values) => Store::Any(values),
        };
        (self.name, Array::parts(store, valid, len))
    }
}

struct ListBuilder {
    reordered: bool,
    nulls: bool,
    escape: bool,
    primitive: bool,
    rows: usize,
    offsets: Vec<i32>,
    validity: Vec<u64>,
    children: usize,
    capacity: usize,
    fields: Vec<FieldBuilder>,
    shapes: Vec<(Rc<Shape>, Vec<usize>)>,
    hosted: Vec<usize>,
    voids: Option<Vec<usize>>,
}

impl ListBuilder {
    const CHUNK: usize = 64;

    fn new(rows: usize, capacity: usize, nulls: bool, voids: bool) -> Self {
        let mut offsets = Vec::with_capacity(rows + 1);
        offsets.push(0);
        Self {
            reordered: false,
            voids: voids.then(Vec::new),
            escape: voids,
            nulls,
            primitive: false,
            rows,
            offsets,
            validity: Bits::ones(rows),
            children: 0,
            capacity,
            fields: Vec::new(),
            shapes: Vec::new(),
            hosted: Vec::new(),
        }
    }

    fn field(&mut self, hint: usize, key: &str) -> Option<usize> {
        let raw = |field: &FieldBuilder| *field.name == *key && !field.name.starts_with('\\');
        if self.fields.get(hint).is_some_and(raw) {
            return Some(hint);
        }
        if let Some(at) = self.fields.iter().position(raw) {
            return Some(at);
        }
        let name = match DotPath::plain(key) {
            true => Arc::from(key),
            false if self.escape => {
                let name = DotPath::escape(key);
                if let Some(at) = self.fields.iter().position(|f| *f.name == *name) {
                    return Some(at);
                }
                Arc::from(name.as_ref())
            }
            false => return None,
        };
        self.fields
            .push(FieldBuilder::new(name, self.children, true));
        Some(self.fields.len() - 1)
    }

    fn layout(&mut self, shape: &Rc<Shape>) -> Option<usize> {
        if let Some(at) = self
            .shapes
            .iter()
            .position(|(known, _)| Rc::ptr_eq(known, shape))
        {
            return Some(at);
        }
        let slots = shape
            .keys()
            .iter()
            .enumerate()
            .map(|(hint, key)| self.field(hint, key))
            .collect::<Option<Vec<usize>>>()?;
        self.reordered |= !slots.is_sorted();
        self.shapes.push((shape.clone(), slots));
        Some(self.shapes.len() - 1)
    }

    #[inline(always)]
    fn item(&mut self, item: &Variable) -> Option<()> {
        if self.primitive {
            let field = self.fields.first_mut()?;
            match item {
                Variable::Object(_) | Variable::Array(_) => return None,
                Variable::Null => field.missing(),
                value => field.push(value, self.capacity),
            }
            self.children += 1;
            return Some(());
        }
        let child = self.children;
        let map = match (item, &mut self.voids) {
            (Variable::Object(map), _) => map.borrow(),
            (Variable::Null, Some(voids)) => {
                voids.push(child);
                self.fields.iter_mut().for_each(FieldBuilder::missing);
                self.children += 1;
                return Some(());
            }
            _ => return None,
        };
        let touched = match map.slots() {
            Some((_, values)) => {
                let layout = self.layout(map.shape()?)?;
                let (fields, capacity, nulls) = (&mut self.fields, self.capacity, self.nulls);
                for (&at, value) in self.shapes[layout].1.iter().zip(values) {
                    match (nulls, value) {
                        (true, Variable::Null) => fields[at].missing(),
                        _ => fields[at].push(value, capacity),
                    }
                }
                values.len()
            }
            None => {
                let mut previous = 0;
                for (hint, (key, value)) in map.iter().enumerate() {
                    let at = self.field(hint, key)?;
                    self.reordered |= at < previous;
                    previous = at;
                    match (self.nulls, value) {
                        (true, Variable::Null) => self.fields[at].missing(),
                        _ => self.fields[at].push(value, self.capacity),
                    }
                }
                map.len()
            }
        };
        if too_sparse(self.capacity, self.fields.len(), touched) {
            return None;
        }
        if touched != self.fields.len() {
            self.fields
                .iter_mut()
                .filter(|field| field.len == child)
                .for_each(FieldBuilder::missing);
        }
        self.children += 1;
        Some(())
    }

    fn host(&mut self, row: usize) {
        self.hosted.push(row);
        Bits::set(&mut self.validity, row, false);
    }

    fn row(&mut self, row: usize, items: &[Variable]) {
        let start = self.children;
        if items.iter().try_for_each(|item| self.item(item)).is_none() {
            self.fields
                .iter_mut()
                .for_each(|field| field.truncate(start));
            if let Some(voids) = &mut self.voids {
                voids.retain(|&child| child < start);
            }
            self.children = start;
            self.host(row);
        }
    }

    fn close(&mut self) -> Option<()> {
        self.offsets.push(i32::try_from(self.children).ok()?);
        Some(())
    }

    fn each(mut self, column: &Column) -> Option<Shred> {
        for row in 0..self.rows {
            if !column.valid(row) {
                Bits::set(&mut self.validity, row, false);
                self.close()?;
                continue;
            }
            match column.values {
                Values::Any(values) => match values.get(row) {
                    Some(Variable::Array(items)) => self.row(row, &items.borrow()),
                    Some(Variable::Null) => Bits::set(&mut self.validity, row, false),
                    _ => self.host(row),
                },
                Values::List {
                    child: Dictionary::Any(items),
                    ..
                } => match column.range(row).and_then(|(a, b)| items.get(a..b)) {
                    Some(slice) => self.row(row, slice),
                    None => self.host(row),
                },
                Values::List { child, .. } => match column.range(row) {
                    Some((a, b)) => {
                        let child = child.column();
                        let items: Vec<Variable> =
                            (a..b).map(|item| child.variable(item)).collect();
                        self.row(row, &items)
                    }
                    None => self.host(row),
                },
                _ => return None,
            }
            self.close()?;
        }
        Some(self.finish())
    }

    fn uniform(mut self, column: &Column, values: &[Variable]) -> Option<Option<Shred>> {
        let mut lists = Vec::with_capacity(self.rows);
        for row in 0..self.rows {
            match values.get(row) {
                _ if !column.valid(row) => Bits::set(&mut self.validity, row, false),
                Some(Variable::Null) => Bits::set(&mut self.validity, row, false),
                Some(Variable::Array(items)) => {
                    let list = items.borrow();
                    self.children += list.len();
                    lists.push(list);
                }
                _ => self.host(row),
            }
            if self.close().is_none() {
                return Some(None);
            }
        }
        self.capacity = self.children;
        self.children = 0;
        let mut items = Vec::with_capacity(self.capacity.min(Self::CHUNK));
        let mut last = (0, 0, 0);
        let mut all = lists.iter().flat_map(|list| list.iter()).peekable();
        while all.peek().is_some() {
            for item in all.by_ref().take(Self::CHUNK) {
                let Variable::Object(map) = item else {
                    return None;
                };
                let map = map.borrow();
                let (shape, values) = map.slots()?;
                if shape.id() != last.0 || self.children == 0 {
                    let known = self.shapes.len();
                    let layout = self.layout(map.shape()?)?;
                    let slots = &self.shapes[layout].1;
                    if layout >= known && too_sparse(self.capacity, self.fields.len(), slots.len())
                    {
                        return Some(None);
                    }
                    if layout >= known
                        && slots
                            .iter()
                            .enumerate()
                            .any(|(at, slot)| slots[..at].contains(slot))
                    {
                        return None;
                    }
                    last = (shape.id(), layout, slots.len());
                }
                if last.2 != values.len() {
                    return None;
                }
                items.push((
                    last.1,
                    Ref::map(map, |map| map.slots().map_or(&[][..], |(_, values)| values)),
                ));
                self.children += 1;
            }
            self.spread(&items);
            items.clear();
        }
        Some(Some(self.finish()))
    }

    fn spread(&mut self, items: &[(usize, Ref<'_, [Variable]>)]) {
        let (capacity, start, nulls) = (self.capacity, self.children - items.len(), self.nulls);
        let shapes = &self.shapes;
        for (index, field) in self.fields.iter_mut().enumerate() {
            let slot = |layout: usize| {
                shapes
                    .get(layout)
                    .and_then(|(_, slots)| slots.iter().position(|&at| at == index))
            };
            let fixed = (0..shapes.len())
                .map(slot)
                .reduce(|a, b| a.filter(|&a| Some(a) == b))
                .flatten();
            let items = items
                .get(field.len.saturating_sub(start)..)
                .unwrap_or_default();
            match fixed {
                Some(at) => field.run(
                    items.iter().filter_map(|(_, values)| values.get(at)),
                    capacity,
                    nulls,
                ),
                None => items.iter().for_each(|(layout, values)| {
                    match slot(*layout).and_then(|at| values.get(at)) {
                        Some(Variable::Null) if nulls => field.missing(),
                        Some(value) => field.push(value, capacity),
                        None => field.missing(),
                    }
                }),
            }
        }
    }

    fn finish(self) -> Shred {
        let validity = match Bits::ones(self.rows) == self.validity {
            true => None,
            false => Some(Rc::from(self.validity)),
        };
        let items = self.voids.filter(|voids| !voids.is_empty()).map(|voids| {
            let mut bits = Bits::ones(self.children);
            voids
                .iter()
                .for_each(|&child| Bits::set(&mut bits, child, false));
            Rc::from(bits)
        });
        Shred {
            reordered: self.reordered,
            frame: Frame {
                offsets: self.offsets.into(),
                validity,
                children: self.children,
            },
            fields: self.fields.into_iter().map(FieldBuilder::array).collect(),
            hosted: self.hosted.into(),
            items,
        }
    }
}

impl Shred {
    pub(crate) fn scalars(values: &[Variable]) -> Option<Array> {
        let mut field = FieldBuilder::new(Arc::from(""), 0, false);
        for value in values {
            match value {
                Variable::Null => field.missing(),
                Variable::Number(_) | Variable::String(_) | Variable::Bool(_) => {
                    field.push(value, values.len());
                    if matches!(field.cells, Cells::Any(_)) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        if matches!(field.cells, Cells::Empty) {
            return None;
        }
        Some(field.array().1)
    }

    pub fn plain(column: &Column) -> Option<Shred> {
        let (Values::Any([Variable::Array(items)]), true) = (column.values, column.valid(0)) else {
            return None;
        };
        let items = items.borrow();
        let len = items.len();
        let mut names: Vec<Arc<str>> = Vec::new();
        let mut cells: Vec<(Vec<Variable>, Vec<u64>)> = Vec::new();
        for (at, item) in items.iter().enumerate() {
            let Variable::Object(map) = item else {
                return None;
            };
            let map = map.borrow();
            let (shape, values) = map.slots()?;
            for (key, value) in shape.keys().iter().zip(values) {
                let key: &str = key;
                if !DotPath::plain(key) {
                    return None;
                }
                let field = match names.iter().position(|name| name.as_ref() == key) {
                    Some(field) => field,
                    None => {
                        if too_sparse(len, names.len() + 1, values.len()) {
                            return None;
                        }
                        names.push(Arc::from(key));
                        cells.push((vec![Variable::Null; len], vec![0u64; len.div_ceil(64)]));
                        names.len() - 1
                    }
                };
                cells[field].0[at] = value.clone();
                Bits::set(&mut cells[field].1, at, true);
            }
        }
        let fields = names
            .into_iter()
            .zip(cells)
            .map(|(name, (values, present))| {
                let valid = (!Bits::full(&present, 0, len)).then_some(present);
                (name, Array::parts(Store::Any(values), valid, len))
            })
            .collect();
        Some(Shred {
            reordered: false,
            frame: Frame {
                offsets: Rc::from([0, i32::try_from(len).ok()?]),
                validity: None,
                children: len,
            },
            fields,
            hosted: Rc::from([]),
            items: None,
        })
    }

    pub fn of(column: &Column, rows: usize) -> Option<Shred> {
        Self::shred(column, rows, false, false)
    }

    pub fn entity(column: &Column, rows: usize) -> Option<Shred> {
        Self::shred(column, rows, false, true)
    }

    pub fn sparse(column: &Column, rows: usize) -> Option<Shred> {
        Self::shred(column, rows, true, true)
    }

    fn shred(column: &Column, rows: usize, nulls: bool, voids: bool) -> Option<Shred> {
        let capacity = match column.values {
            Values::Any(values) => {
                if let Some(shred) = ListBuilder::new(rows, 0, nulls, voids).uniform(column, values)
                {
                    return shred;
                }
                values
                    .iter()
                    .take(rows)
                    .map(|value| match value {
                        Variable::Array(items) => items.borrow().len(),
                        _ => 0,
                    })
                    .sum()
            }
            Values::List { child, .. } => child.len(),
            _ => return None,
        };
        ListBuilder::new(rows, capacity, nulls, voids).each(column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use zen_expression::lane::ShortKey;

    #[test]
    fn wide_siblings_keep_insertion_order_and_reuse_slots() {
        let mut shred = Shredder::new(2);
        for i in 0..80 {
            assert_eq!(shred.child(0, &format!("x{i}")), i + 1);
        }
        for i in (0..80).rev() {
            assert_eq!(shred.child(0, &format!("x{i}")), i + 1);
        }
        assert_eq!(shred.nodes[0].children.len(), 80);
        for (i, (key, child)) in shred.nodes[0].children.iter().enumerate() {
            assert_eq!(key.as_ref(), format!("x{i}"));
            assert_eq!(*child, i + 1);
        }
    }

    struct Coder<'d> {
        data: &'d [u8],
        slots: [u8; Interner::SLOTS],
        entries: Vec<((u64, u64, usize), usize)>,
    }

    impl<'d> Coder<'d> {
        fn new(data: &'d [u8]) -> Self {
            Self {
                data,
                slots: [u8::MAX; Interner::SLOTS],
                entries: Vec::new(),
            }
        }

        #[inline]
        fn code(&mut self, lo: usize, hi: usize) -> Option<i32> {
            let len = hi.checked_sub(lo)?;
            let key = (
                ShortKey::at(self.data, lo, len),
                ShortKey::at(self.data, lo + 8, len.saturating_sub(8)),
                len,
            );
            let mut slot = Interner::slot(key);
            loop {
                match self.slots[slot] {
                    u8::MAX => {
                        if self.entries.len() >= Interner::LIMIT || hi > self.data.len() {
                            return None;
                        }
                        self.slots[slot] = self.entries.len() as u8;
                        self.entries.push((key, lo));
                        return i32::try_from(self.entries.len() - 1).ok();
                    }
                    at => {
                        let (k, a) = self.entries[at as usize];
                        if k == key
                            && (len <= 16 || self.data.get(a..a + len) == self.data.get(lo..hi))
                        {
                            return Some(i32::from(at));
                        }
                        slot = (slot + 1) % Interner::SLOTS;
                    }
                }
            }
        }

        fn scan(&mut self, offsets: &[i32]) -> Option<Vec<i32>> {
            let mut codes = Vec::with_capacity(offsets.len().saturating_sub(1));
            for (at, w) in offsets.windows(2).enumerate() {
                if at == Interner::SAMPLE && self.entries.len() > Interner::SAMPLED {
                    return None;
                }
                codes.push(self.code(usize::try_from(w[0]).ok()?, usize::try_from(w[1]).ok()?)?);
            }
            Some(codes)
        }

        fn codes(mut self, offsets: &[i32]) -> Option<(Vec<i32>, Dict)> {
            let codes = self.scan(offsets)?;
            let mut dict_offsets = Vec::with_capacity(self.entries.len() + 1);
            let mut text = String::new();
            dict_offsets.push(0);
            for &((_, _, len), lo) in &self.entries {
                text.push_str(std::str::from_utf8(self.data.get(lo..lo + len)?).ok()?);
                dict_offsets.push(i32::try_from(text.len()).ok()?);
            }
            Some((
                codes,
                Dict::Text {
                    offsets: dict_offsets,
                    data: text,
                },
            ))
        }
    }

    struct Random(u64);

    impl Random {
        fn next(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n.max(1)
        }

        fn text(&mut self, wide: u64) -> Value {
            let pool = [
                "",
                "a",
                "ab",
                "abc",
                "loan",
                "saving",
                "savings",
                "checking",
                "currency",
                "a much longer text value",
                "a much longer text valuf",
                "ü€x",
            ];
            match wide {
                0 => json!(pool[self.next(pool.len() as u64) as usize]),
                spread => json!(format!("w{}", self.next(spread))),
            }
        }

        fn value(&mut self, kind: u64, wide: u64) -> Value {
            match kind {
                0 => json!(self.next(5000)),
                1 => json!(self.next(5000) as f64 / 8.0),
                2 => self.text(wide),
                3 => json!(self.next(2) == 0),
                4 => Value::Null,
                5 => json!([self.next(3)]),
                6 => json!({"x": 1}),
                _ => serde_json::from_str("123456789012345678901234567890").unwrap_or(Value::Null),
            }
        }

        fn rows(&mut self, mixed: u64) -> Vec<Variable> {
            let keys = ["balance", "kind", "active", "rate", "note"];
            let kinds: Vec<u64> = (0..keys.len()).map(|_| self.next(4)).collect();
            let wide = [0, 0, 0, 8, 16, 17, 18, 40, 64, 65, 90][self.next(11) as usize];
            let many = self.next(4) == 0;
            (0..self.next(70) + 1)
                .map(|_| {
                    if self.next(12) == 0 {
                        let kind = self.next(3);
                        return Variable::from(self.value(kind, wide));
                    }
                    let items: Vec<Value> = (0..self.next(if many { 40 } else { 6 }))
                        .map(|_| {
                            if mixed > 0 && self.next(200 / mixed) == 0 {
                                let kind = self.next(8);
                                return self.value(kind, wide);
                            }
                            let mut map = serde_json::Map::new();
                            for (at, key) in keys.iter().enumerate() {
                                if mixed > 0 && self.next(12) == 0 {
                                    continue;
                                }
                                let kind = match mixed > 0 && self.next(40) == 0 {
                                    true => self.next(8),
                                    false => kinds[at],
                                };
                                map.insert(key.to_string(), self.value(kind, wide));
                            }
                            let odd = if mixed == 2 { self.next(300) } else { 9 };
                            match odd {
                                0 => {
                                    map.insert("a.b".to_string(), json!(1));
                                }
                                1 => {
                                    (0..40).for_each(|at| {
                                        map.insert(format!("k{at}"), json!(at));
                                    });
                                }
                                _ => {}
                            }
                            Value::Object(map)
                        })
                        .collect();
                    Variable::from(Value::Array(items))
                })
                .collect()
        }
    }

    fn render(shred: Option<Shred>) -> String {
        let Some(shred) = shred else {
            return "none".to_string();
        };
        let fields: Vec<String> = shred
            .fields
            .iter()
            .map(|(name, array)| format!("{name}={array:?}"))
            .collect();
        format!(
            "{:?} {:?} {} {:?} {fields:?}",
            shred.frame.offsets, shred.frame.validity, shred.frame.children, shred.hosted
        )
    }

    fn recoded(shred: &Option<Shred>) -> usize {
        let fields = shred.iter().flat_map(|shred| shred.fields.iter());
        fields
            .map(|(_, array)| match array.store() {
                Store::Coded { codes, dict } => {
                    let Dict::Text { offsets, data } = dict.as_ref() else {
                        panic!("coded text dictionary");
                    };
                    let mut spelled = vec![0i32];
                    let mut text = String::new();
                    for &code in codes.iter() {
                        let at = usize::try_from(code).unwrap_or(usize::MAX);
                        text.push_str(&data[offsets[at] as usize..offsets[at + 1] as usize]);
                        spelled.push(text.len() as i32);
                    }
                    let (again, dict_again) = Coder::new(text.as_bytes())
                        .codes(&spelled)
                        .expect("old coder codes");
                    assert_eq!(again.as_slice(), codes.as_ref());
                    assert_eq!(format!("{dict_again:?}"), format!("{dict:?}"));
                    1
                }
                Store::Text { offsets, data } => {
                    assert!(Coder::new(data.as_bytes()).codes(offsets).is_none());
                    0
                }
                _ => 0,
            })
            .sum()
    }

    #[test]
    fn uniform_lists_shred_like_row_by_row() {
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let (mut uniform, mut coded) = (0, 0);
        for round in 0..3000u64 {
            let rows = random.rows(round % 3);
            let count = rows.len();
            let valid = Bits::of(count, |_| random.next(9) != 0);
            let column = match round % 2 {
                0 => Column::new(Values::Any(&rows)),
                _ => Column::with_validity(Values::Any(&rows), &valid, 0),
            };
            let capacity = rows
                .iter()
                .map(|value| match value {
                    Variable::Array(items) => items.borrow().len(),
                    _ => 0,
                })
                .sum();
            let generic = ListBuilder::new(count, capacity, false, false).each(&column);
            coded += recoded(&generic);
            let expected = render(generic);
            if let Some(shred) =
                ListBuilder::new(count, capacity, false, false).uniform(&column, &rows)
            {
                uniform += 1;
                assert_eq!(render(shred), expected, "round {round}");
            }
            assert_eq!(render(Shred::of(&column, count)), expected, "round {round}");
            let sparse = render(ListBuilder::new(count, capacity, true, true).each(&column));
            if let Some(shred) =
                ListBuilder::new(count, capacity, true, true).uniform(&column, &rows)
            {
                assert_eq!(render(shred), sparse, "round {round}");
            }
            assert_eq!(
                render(Shred::sparse(&column, count)),
                sparse,
                "round {round}"
            );
        }
        assert!(uniform > 1000 && coded > 1000, "{uniform} {coded}");
    }

    fn values(shred: Option<Shred>) -> String {
        let Some(shred) = shred else {
            return "none".to_string();
        };
        let fields: Vec<String> = shred
            .fields
            .into_iter()
            .map(|(name, array)| {
                let len = array.len();
                let valid: Vec<bool> = (0..len).map(|at| array.valid(at)).collect();
                let leaf = Leaf::typed(array);
                let cells: Vec<String> = (0..len)
                    .map(|at| match valid[at] {
                        true => format!("{:?}", leaf.get(at)),
                        false => "-".to_string(),
                    })
                    .collect();
                format!("{name}={cells:?}")
            })
            .collect();
        format!(
            "{:?} {:?} {} {:?} {fields:?}",
            shred.frame.offsets, shred.frame.validity, shred.frame.children, shred.hosted
        )
    }

    #[test]
    fn plain_lists_hold_the_shredded_values() {
        let mut random = Random(0x2545_F491_4F6C_DD1D);
        let mut plain = 0;
        for round in 0..3000u64 {
            let rows = random.rows(round % 3);
            for row in rows.iter().take(4) {
                let one = std::slice::from_ref(row);
                let column = Column::new(Values::Any(one));
                if let Some(shred) = Shred::plain(&column) {
                    plain += 1;
                    assert_eq!(
                        values(Some(shred)),
                        values(Shred::of(&column, 1)),
                        "round {round}"
                    );
                }
            }
        }
        assert!(plain > 3000, "{plain}");
    }

    fn paths(shelved: &Shelved) -> Vec<&str> {
        shelved
            .fields
            .iter()
            .map(|(path, _)| path.as_ref())
            .collect()
    }

    #[test]
    fn distinct_keys_per_item_fall_back_without_losing_rows() {
        let inputs: Vec<_> = (0..1100)
            .map(|i| Variable::from(json!({format!("field{i}"): i})))
            .collect();
        let rows = Shredder::rows(&inputs);
        assert_eq!(paths(&rows), [""]);
        for at in [0, 549, 1099] {
            assert_eq!(rows.fields[0].1.get(at).to_value(), inputs[at].to_value());
        }
        let lists = [Variable::from_array(inputs)];
        let column = Column::new(Values::Any(&lists));
        assert!(Shred::plain(&column).is_none());
        for shred in [
            Shred::of(&column, 1),
            Shred::entity(&column, 1),
            Shred::sparse(&column, 1),
        ] {
            if let Some(shred) = shred {
                assert_eq!(shred.hosted.as_ref(), &[0]);
                assert_eq!(shred.frame.children, 0);
            }
        }
    }

    #[test]
    fn batch_rows_keep_a_clashing_path_whole() {
        let rows: Vec<Variable> = [
            json!({"a": {"b": "x"}, "z": 1}),
            json!({"a": {"b": {"c": 1}}}),
            json!({"a": {"d": 2}}),
        ]
        .into_iter()
        .map(Variable::from)
        .collect();
        let shelved = Shredder::rows(&rows);
        assert_eq!(paths(&shelved), ["a.b", "z", "a.d"]);
        let whole = &shelved.fields[0].1;
        assert_eq!(whole.get(0).to_value(), json!("x"));
        assert_eq!(whole.get(1).to_value(), json!({"c": 1}));
        assert_eq!(whole.get(2), Variable::Null);
    }

    #[test]
    fn layered_rows_put_shells_before_the_paths_under_them() {
        let rows: Vec<Variable> = [
            json!({"a": {"b": {"c": 1}}}),
            json!({"a": {}}),
            json!({"a": {"b": "x"}, "z": 1}),
            json!({"a": null}),
        ]
        .into_iter()
        .map(Variable::from)
        .collect();
        let shelved = Shredder::layered(&rows);
        assert_eq!(paths(&shelved), ["a", "a.b", "a.b.c", "z"]);
        let column = |at: usize| shelved.fields[at].1.column();
        let shell = column(0);
        assert_eq!(
            (0..4).map(|row| shell.valid(row)).collect::<Vec<_>>(),
            [false, true, false, true]
        );
        assert_eq!(shell.variable(1).to_value(), json!({}));
        assert_eq!(shelved.fields[1].1.get(2).to_value(), json!("x"));
        assert!(!column(1).valid(0));
        assert_eq!(shelved.fields[2].1.get(0).to_value(), json!(1));
    }

    #[test]
    fn single_rows_drop_absent_paths_that_clash() {
        let first = Variable::from(json!({"a": {"b": {"c": 1}}, "z": 1}));
        let (_, seen) = Shredder::single(&first, &[]);
        assert_eq!(
            seen.iter().map(|p| p.as_ref()).collect::<Vec<_>>(),
            ["a.b.c", "z"]
        );
        let odd = Variable::from(json!({"a": {"b": "x"}}));
        let (shelved, fresh) = Shredder::single(&odd, &seen);
        assert_eq!(paths(&shelved), ["z", "a.b"]);
        assert!(fresh.is_empty());
        let (shelved, fresh) = Shredder::single(&first, &seen);
        assert_eq!(paths(&shelved), ["a.b.c", "z"]);
        assert!(fresh.is_empty());
        let dotted = Variable::from(json!({"a.b": 1}));
        let (shelved, fresh) = Shredder::single(&dotted, &seen);
        assert_eq!(paths(&shelved), [""]);
        assert!(fresh.is_empty());
        let (_, fresh) = Shredder::single(&Variable::from(json!(5)), &[]);
        assert!(fresh.is_empty());
    }

    #[test]
    fn batch_rows_keep_the_root_whole_when_one_row_needs_it() {
        let rows: Vec<Variable> = [json!({"a.b": 1}), json!({"x": 1}), json!(5)]
            .into_iter()
            .map(Variable::from)
            .collect();
        let shelved = Shredder::rows(&rows);
        assert_eq!(paths(&shelved), [""]);
        let root = &shelved.fields[0].1;
        assert_eq!(root.get(1).to_value(), json!({"x": 1}));
        assert_eq!(root.get(2).to_value(), json!(5));
    }
}
