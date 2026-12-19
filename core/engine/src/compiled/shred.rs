use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::leaf::{Bits, ColumnBuilder, Leaf};
use crate::compiled::output::OutputColumn;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Dictionary, Scaled, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(crate) struct Normalizer;

type Outputs<'a> = Vec<(Arc<str>, OutputColumn<'a>)>;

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

    pub(super) fn into_fields(mut self) -> Fields {
        std::mem::take(&mut self.fields)
    }

    pub(super) fn names(&self) -> Box<[Arc<str>]> {
        self.fields
            .iter()
            .take(512)
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub(crate) fn columns(&self) -> zen_expression::lane::Columns<'_> {
        let mut columns =
            zen_expression::lane::Columns::with_capacity(self.rows, self.fields.len());
        for (path, leaf) in &self.fields {
            columns = columns.column(path, leaf.materialize_column());
        }
        columns
    }
}

// A distinct key per record turns a linear input into a quadratic matrix.
// Use the existing whole-value path when both the allocation and the
// amplification over the observed record width are large.
fn too_sparse(rows: usize, columns: usize, width: usize) -> bool {
    columns > width.max(1).saturating_mul(16) && rows.saturating_mul(columns) > (1 << 20)
}

// Map immediate fields without descending into nested containers. Most
// batches have one key order. On the first inversion, recover earlier
// insertion slots from their existing masks and track further rows in order.
pub(crate) struct Members {
    fields: Shredder,
    slots: Option<Vec<(usize, Vec<u64>)>>,
    row: usize,
}

impl Members {
    pub fn new(rows: usize) -> Self {
        Self {
            fields: Shredder::new(rows),
            slots: None,
            row: 0,
        }
    }

    // The opener supplies immediate, plain fields in declaration order.
    // A failed guard aborts before the partially packed batch is exposed.
    pub fn push<'k>(
        &mut self,
        width: usize,
        row: impl Iterator<Item = Option<(&'k str, &'k Variable)>>,
    ) -> bool {
        let fields = &mut self.fields;
        let mut previous = 0;
        let mut next = 0;
        for pair in row {
            let Some((key, field)) = pair else {
                return false;
            };
            let at = fields.child(0, key);
            if too_sparse(fields.rows, fields.nodes.len() - 1, width) {
                return false;
            }
            if at < previous && self.slots.is_none() {
                self.slots = Some(
                    fields
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, (_, _, mask))| (i + 1, mask.clone()))
                        .collect(),
                );
                next = previous;
            }
            if let Some(slots) = &mut self.slots {
                let index = match slots[next..].iter().position(|(id, _)| *id == at) {
                    Some(index) => next + index,
                    None => {
                        if too_sparse(fields.rows, slots.len() + 1, width) {
                            return false;
                        }
                        slots.push((at, vec![0; fields.rows.div_ceil(64)]));
                        slots.len() - 1
                    }
                };
                Bits::on(&mut slots[index].1, self.row);
                next = index + 1;
            }
            fields.put(at, self.row, field.clone());
            previous = at;
        }
        self.row += 1;
        true
    }

    pub fn finish<'a>(
        self,
    ) -> (
        Vec<(Arc<str>, Leaf<'a>)>,
        Option<Vec<(Arc<str>, Rc<[u64]>)>>,
    ) {
        let fields = self.fields.fields();
        let order = self.slots.map(|slots| {
            slots
                .into_iter()
                .map(|(id, bits)| (fields[id - 1].0.clone(), bits.into()))
                .collect()
        });
        (fields, order)
    }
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
        // An empty first segment (".child") is still a named parent.
        let path: Arc<str> = match node == 0 {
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
        match Self::pack(inputs) {
            Some(fields) => Shelved {
                rows: inputs.len(),
                fields,
            },
            None => Shelved::whole(inputs),
        }
    }

    // These fields own their buffers. Instantiate them with the caller's
    // column lifetime so a nested domain can also carry borrowed leaves.
    pub(crate) fn pack<'a>(inputs: &[Variable]) -> Option<Vec<(Arc<str>, Leaf<'a>)>> {
        let mut shredder = Self::new(inputs.len());
        let mut widest = 0;
        for (row, input) in inputs.iter().enumerate() {
            if matches!(input, Variable::Null) {
                return None;
            }
            let start = shredder.columns.len();
            shredder.kept(input, 0, row);
            widest = widest.max(shredder.columns.len() - start);
            if too_sparse(inputs.len(), shredder.columns.len(), widest) {
                return None;
            }
        }
        // Empty roots are implicit only in a field layout. Once a row needs a
        // whole value, missing root slots must retain the original objects.
        if let Some(column) = shredder.nodes[0].column {
            if !Bits::full(&shredder.columns[column].2, 0, inputs.len()) {
                return None;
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

    fn path(&mut self, path: &str) -> usize {
        path.split('.')
            .fold(0, |parent, key| self.child(parent, key))
    }

    fn fields<'a>(self) -> Vec<(Arc<str>, Leaf<'a>)> {
        let mut columns: Vec<Option<_>> = self.columns.into_iter().map(Some).collect();
        self.nodes
            .iter()
            .filter_map(|node| columns[node.column?].take())
            .map(|(path, values, present)| {
                let leaf = Self::field(values, present);
                (path, leaf)
            })
            .collect()
    }

    fn field<'a>(values: Vec<Variable>, present: Vec<u64>) -> Leaf<'a> {
        let vacant = values
            .iter()
            .enumerate()
            .any(|(row, value)| Bits::get(&present, row) && Self::vacant(value));
        // Field presence is independent of a typed value's validity. A
        // missing field can still be appended later in a different position.
        let rows = values.len();
        let field = if vacant {
            Leaf::Any(values.into())
        } else {
            Self::typed(values, &present)
        };
        if Bits::full(&present, 0, rows) {
            field
        } else {
            Leaf::masked(field, &present.into())
        }
    }

    fn typed<'a>(values: Vec<Variable>, present: &[u64]) -> Leaf<'a> {
        let mut field = ColumnBuilder::with_capacity(values.len());
        for (row, value) in values.into_iter().enumerate() {
            if !Bits::get(present, row) {
                field.push_null();
            } else if matches!(&value, Variable::Number(n) if Scaled::parts(n).is_none()) {
                // Preserve the original representation of wide or signed-zero decimals.
                field.push_any(value);
            } else {
                field.push_variable(value);
            }
        }
        Leaf::typed(field.finish())
    }

    fn shelved<'a>(
        inputs: &[Variable],
        mut shredder: Self,
        clashing: Vec<Arc<str>>,
    ) -> Option<Vec<(Arc<str>, Leaf<'a>)>> {
        let rows = inputs.len();
        if !clashing.is_empty() {
            shredder = Self::new(rows);
            shredder.whole = clashing;
            for (row, input) in inputs.iter().enumerate() {
                shredder.kept(input, 0, row);
            }
        }
        if shredder.nodes.iter().any(|node| node.reordered) && !shredder.order_columns(inputs) {
            return None;
        }
        let fields = shredder
            .columns
            .into_iter()
            .map(|(path, values, present)| {
                let leaf = Self::field(values, present);
                (path, leaf)
            })
            .collect();
        Some(fields)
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

    pub(crate) fn row(input: &Variable) -> Shelved {
        Self::named_row(input, &[])
    }

    // The caller can lend names. Only the current object supplies the
    // fields and their order, including when an ancestor changes shape.
    pub(super) fn named_row(input: &Variable, names: &[Arc<str>]) -> Shelved {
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
                let key = names
                    .get(fields.len())
                    .filter(|k| k.as_ref() == path)
                    .cloned()
                    .unwrap_or_else(|| Arc::from(path));
                fields.push((key, Self::lone(value, &mut present)));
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

    fn flat(value: &Variable, path: &mut String, root: bool, out: &mut impl FnMut(&str, Variable)) {
        match value {
            Variable::Object(map) => {
                // Once a nested receiver is shared, splitting its properties
                // would erase the identity needed by a later alias write.
                if !root && Rc::strong_count(map) > 1 {
                    out(path, value.clone());
                    return;
                }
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
                if node != 0 && Rc::strong_count(map) > 1 {
                    self.put(node, row, value.clone());
                    return;
                }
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
        output: impl Fn(T) -> Variable,
    ) -> (Outputs<'a>, Vec<Option<E>>) {
        let mut shredder = Self::new(results.len());
        let errors = results
            .into_iter()
            .enumerate()
            .map(|(row, result)| match result {
                Ok(value) => {
                    // An interpreted response can still borrow its input.
                    // Detach once before splitting the visible record.
                    let value = crate::compiled::runtime::Data::public_value(output(value), &[]);
                    shredder.kept(&value, 0, row);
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

    pub(crate) fn exact<'a>(self) -> Outputs<'a> {
        self.columns
            .into_iter()
            .map(|(path, values, present)| {
                // Nulls have no payload. Keep their path present in the output.
                let leaf = Leaf::masked(Self::typed(values, &present), &present.into());
                (path, OutputColumn::exact(leaf))
            })
            .collect()
    }
}

impl Leaf<'_> {
    // Both date conversion and receiver identity need to recognize
    // opaque storage. This is a descriptor check, including on views.
    // Only a selected value can tell us what a dynamic cell contains.
    pub(crate) fn dynamic_storage(&self) -> bool {
        self.has_dating() || self.any_storage(|col| Normalizer::dynamic(&col, |_| true))
    }
}

impl Normalizer {
    // Preserve the external handle, including its cached physical descriptor
    // and validity, unless this invocation actually changes representation.
    pub(crate) fn input(leaf: &mut Leaf<'_>) {
        let Leaf::Input(external) = leaf else {
            Self::normalize(leaf);
            return;
        };
        let (column, rows) = (external.column, external.rows);
        if let Some(value) = Self::source_dates(column, rows) {
            *leaf = match leaf.presence(rows) {
                Some(bits) => Leaf::masked(value, &bits.into()),
                None => value,
            };
            crate::compiled::census::Census::domain("source date conversion", rows, 0);
        } else if let Some(validated) = Self::validated(column, rows) {
            *leaf = Leaf::input(validated, rows);
            crate::compiled::census::Census::domain("validated text input", rows, 0);
        } else {
            crate::compiled::census::Census::domain("external descriptor reused", 1, 0);
        }
    }

    // This guard examines physical kinds only. Values belong to the
    // selected domain, even when the backing handle is shared.
    pub(crate) fn may_convert(leaf: &Leaf<'_>) -> bool {
        leaf.dynamic_storage()
    }

    pub(crate) fn normalize(leaf: &mut Leaf<'_>) {
        let input = Self::child(leaf.clone());
        if !leaf.same(&input) {
            crate::compiled::census::Census::domain("child date conversion", leaf.len(), 0);
            *leaf = input;
        }
    }

    // A schema belongs to the decision that declared it. At the next
    // decision boundary, expose the original text of converted dates.
    // A forwarded, already normalized input bypasses this at the call.
    // Hand-built programs can also supply external dynamic cells directly.
    pub(crate) fn child<'a>(leaf: Leaf<'a>) -> Leaf<'a> {
        match &leaf {
            Leaf::Input(input) => {
                if let Some(value) = Self::source_dates(input.column, input.rows) {
                    return match leaf.presence(input.rows) {
                        Some(bits) => Leaf::masked(value, &bits.into()),
                        None => value,
                    };
                }
            }
            Leaf::Any(_) | Leaf::Typed(_) => {
                if let Some(converted) = Self::source_dates(leaf.materialize_column(), leaf.len()) {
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
            Leaf::Dated(dated) => return Self::child(dated.dense().clone()),
            Leaf::List(list) => {
                let child = Self::child(list.child.clone());
                if !child.same(&list.child) {
                    return crate::compiled::leaf::List::leaf(
                        child,
                        list.offsets.clone(),
                        list.valid.clone(),
                    );
                }
            }
            Leaf::Records(records) => {
                if let Some(mapped) = records.map_fields(Self::child) {
                    return Leaf::Records(Rc::new(mapped));
                }
            }
            Leaf::Object(object) => {
                if let Some(mapped) = object.map_fields(Self::child) {
                    return mapped;
                }
            }
            Leaf::Picked(_) | Leaf::Stitched(_) | Leaf::Scattered(_) => {
                // Mapped calls can visit one ordinal at a time. Inspect only
                // this wave, never every item in the original list per wave.
                let lazy = leaf.has_dating();
                if !lazy {
                    if !leaf.any_storage(|col| Self::dynamic(&col, |_| true)) {
                        return leaf;
                    }
                    if let Some(records) = leaf.records() {
                        return match records.map_fields(Self::child) {
                            Some(mapped) => Leaf::Records(Rc::new(mapped)),
                            None => leaf,
                        };
                    }
                }
                // A selected declaration must not force the whole backing
                // column even when the selected values are all null.
                let mut rows = 0..leaf.len();
                let convert = lazy || rows.any(|row| DeclaredDates::dated(&leaf.materialize(row)));
                crate::compiled::census::Census::domain(
                    "child date rows inspected",
                    leaf.len() - rows.len(),
                    0,
                );
                if convert {
                    let values = Leaf::Any(
                        (0..leaf.len())
                            .map(|row| Self::original(leaf.materialize(row)))
                            .collect(),
                    );
                    let present = Bits::of(leaf.len(), |row| leaf.present_at(row));
                    if !Bits::full(&present, 0, leaf.len()) {
                        return Leaf::masked(values, &present.into());
                    }
                    return values;
                }
            }
        }
        leaf
    }

    pub(crate) fn original(value: Variable) -> Variable {
        DeclaredDates::prepare(&value, None, zen_expression::context::Timezone::UTC)
            .unwrap_or(value)
    }

    fn source_dates<'a>(column: Column<'_>, rows: usize) -> Option<Leaf<'a>> {
        let dated = DeclaredDates::dated;
        let nested = match column.values {
            Values::Any(values) => {
                let mut cells = values.iter().take(rows);
                let result = cells.any(dated);
                crate::compiled::census::Census::domain(
                    "date source cells inspected",
                    values.len().min(rows) - cells.len(),
                    0,
                );
                result
            }
            Values::List {
                child: Dictionary::Any(values),
                ..
            }
            | Values::Dict {
                values: Dictionary::Any(values),
                ..
            } => values.iter().any(dated),
            Values::Struct { .. }
            | Values::List {
                child: Dictionary::Column(_),
                ..
            }
            | Values::Dict {
                values: Dictionary::Column(_),
                ..
            } => {
                // The descriptor can contain unselected items. Inspect logical
                // rows only after finding a possible source-text date.
                Self::dynamic(&column, |values| values.iter().any(dated))
                    && (0..rows)
                        .any(|row| dated(&crate::compiled::leaf::materialize_native(column, row)))
            }
            _ => false,
        };
        match nested {
            true => Some(Leaf::Any(
                (0..rows)
                    .map(|row| {
                        Self::original(crate::compiled::leaf::materialize_native(column, row))
                    })
                    .collect(),
            )),
            false => None,
        }
    }

    // Only dynamic leaves can retain a date's original spelling. Looking
    // through the physical schema avoids reconstructing every nested array
    // or record merely to decide whether a conversion could be necessary.
    fn dynamic(root: &Column<'_>, check: impl Fn(&[Variable]) -> bool) -> bool {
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
                } if check(values) => return true,
                _ => {}
            }
        }
        false
    }

    fn validated<'a>(column: Column<'a>, rows: usize) -> Option<Column<'a>> {
        let Values::Utf8 { offsets, data } = column.values else {
            return None;
        };
        let text = offsets
            .get(rows)
            .and_then(|&end| usize::try_from(end).ok())
            .and_then(|end| data.get(..end))
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        text.map(|data| Column {
            values: Values::Text { offsets, data },
            validity: column.validity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn external_normalization_keeps_the_input_handle_until_a_conversion_is_needed() {
        let mut leaf = Leaf::input(Column::new(Values::I64(&[8, 9])), 2);
        let first = leaf.clone();
        Normalizer::input(&mut leaf);
        assert!(first.same(&leaf));
        let mut text = Leaf::input(
            Column::new(Values::Utf8 {
                offsets: &[0, 1, 2],
                data: b"ab",
            }),
            2,
        );
        let raw = text.clone();
        Normalizer::input(&mut text);
        assert!(!text.same(&raw));
        assert!(matches!(
            text.materialize_column().values,
            Values::Text { .. }
        ));
        let once = text.clone();
        Normalizer::input(&mut text);
        assert!(text.same(&once));
        let dates = [
            zen_expression::DateValue::from_text("2025-03-22").unwrap(),
            Variable::Null,
        ];
        let mut input = Leaf::input(Column::with_validity(Values::Any(&dates), &[1], 0), 2);
        Normalizer::input(&mut input);
        assert_eq!(input.materialize(0).to_value(), "2025-03-22");
        assert!(!input.present_at(1));
    }

    #[test]
    fn child_views_restore_date_text_and_keep_missing_distinct_from_null() {
        let original = "2025-03-22";
        let date = zen_expression::DateValue::from_text(original).unwrap();
        let dates = Leaf::Any(Rc::from([date, Variable::Null]));
        let projected = dates.pick(&Rc::from([1, 0]));
        let skipped = dates.pick(&Rc::from([1]));
        assert!(Normalizer::child(skipped.clone()).same(&skipped));
        let missing = Leaf::masked(Leaf::nulls(1), &Rc::from([0]));
        let selected = Leaf::stitched(vec![projected, missing], Rc::from([(0, 1), (1, 0), (0, 0)]));
        let input = Normalizer::child(selected);
        assert!(matches!(input.materialize(0), Variable::String(_)));
        assert_eq!(input.materialize(0).to_value(), original);
        assert!(!input.present_at(1));
        assert!(input.present_at(2) && matches!(input.materialize(2), Variable::Null));
        assert!(zen_expression::DateValue::is(&dates.materialize(0)));
    }

    #[test]
    fn child_dates_preserve_record_layout_order_and_unrelated_buffers() {
        use crate::compiled::leaf::{Field, Records};
        let date = zen_expression::DateValue::from_text("2025-03-22").unwrap();
        let dates = Leaf::Any(Rc::from([date]));
        let count = Leaf::input(Column::new(Values::I64(&[9])), 1);
        let fields: Vec<Field<'_>> = vec![
            ("on".into(), dates.clone(), Rc::from([1])),
            ("n".into(), count.clone(), Rc::from([1])),
        ];
        let order = vec![fields[1].clone(), fields[0].clone()];
        let records = Records::new(1, vec![0, 1], vec![1], fields, None).with_order(Some(order));
        let mapped = Normalizer::child(Leaf::Records(Rc::new(records)));
        let mapped = mapped.records().expect("kept record layout");
        assert!(mapped.fields()[1].1.same(&count));
        assert!(mapped.ordered_fields()[0].1.same(&count));
        let field = &mapped.fields()[0].1;
        assert!(mapped.ordered_fields()[1].1.same(field));
        assert!(matches!(field.materialize(0), Variable::String(_)));
        assert!(zen_expression::DateValue::is(&dates.materialize(0)));
    }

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

    #[test]
    fn packed_items_preserve_sparse_values_on_both_sides_of_a_word_boundary() {
        let inputs: Vec<_> = (0..130)
            .map(|row| {
                let mut item = json!({"id": row, "active": row % 3 == 0});
                if row % 4 != 0 {
                    item["label"] = json!(if row % 2 == 0 { "saving" } else { "ü€x" });
                }
                if row % 5 == 0 {
                    item["optional"] = if row % 10 == 0 {
                        json!(null)
                    } else {
                        json!(row)
                    };
                }
                Variable::from(item)
            })
            .collect();
        let fields = Shredder::pack(&inputs).unwrap();
        assert_eq!(fields.len(), 4);
        for (path, leaf) in fields {
            let column = leaf.materialize_column();
            for (row, input) in inputs.iter().enumerate() {
                let input = input.to_value();
                let expected = input.get(path.as_ref());
                assert_eq!(column.valid(row), expected.is_some(), "{path} at row {row}");
                if let Some(value) = expected {
                    assert_eq!(
                        &leaf.materialize(row).to_value(),
                        value,
                        "{path} at row {row}"
                    );
                }
            }
        }
    }

    #[test]
    fn wide_decimals_after_missing_and_scaled_rows_keep_their_values() {
        let wide = Variable::Number(rust_decimal::Decimal::MAX);
        let small = Variable::from(json!(12.5));
        let values = vec![Variable::Null, small.clone(), wide.clone()];
        let leaf = Shredder::typed(values, &[0b110]);
        assert!(!leaf.materialize_column().valid(0));
        assert_eq!(leaf.materialize(1), small);
        assert_eq!(leaf.materialize(2), wide);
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
            assert_eq!(
                rows.fields[0].1.materialize(at).to_value(),
                inputs[at].to_value()
            );
        }
        assert!(Shredder::pack(&inputs).is_none());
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
        assert_eq!(whole.materialize(0).to_value(), json!("x"));
        assert_eq!(whole.materialize(1).to_value(), json!({"c": 1}));
        assert_eq!(whole.materialize(2), Variable::Null);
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
        let column = |at: usize| shelved.fields[at].1.materialize_column();
        let shell = column(0);
        assert_eq!(
            (0..4).map(|row| shell.valid(row)).collect::<Vec<_>>(),
            [false, true, false, true]
        );
        assert_eq!(shell.variable(1).to_value(), json!({}));
        assert_eq!(shelved.fields[1].1.materialize(2).to_value(), json!("x"));
        assert!(!column(1).valid(0));
        assert_eq!(shelved.fields[2].1.materialize(0).to_value(), json!(1));
    }

    #[test]
    fn single_rows_reuse_only_matching_names_and_never_add_absent_paths() {
        let first = Variable::from(json!({"a": {"b": {"c": 1}}, "z": 1}));
        let seen = Shredder::row(&first).names();
        assert_eq!(
            seen.iter().map(|p| p.as_ref()).collect::<Vec<_>>(),
            ["a.b.c", "z"]
        );
        let odd = Variable::from(json!({"a": {"b": "x"}}));
        assert_eq!(paths(&Shredder::named_row(&odd, &seen)), ["a.b"]);
        let reversed = Variable::from(json!({"z": 2}));
        reversed.dot_insert("a.b.c", json!(5).into());
        assert_eq!(
            paths(&Shredder::named_row(&reversed, &seen)),
            ["z", "a.b.c"]
        );
        let dotted = Variable::from(json!({"a.b": 1}));
        assert_eq!(paths(&Shredder::named_row(&dotted, &seen)), [""]);
        assert_eq!(
            paths(&Shredder::named_row(&Variable::from(json!(5)), &seen)),
            [""]
        );
        let repeated = Shredder::named_row(&first, &seen);
        assert_eq!(paths(&repeated), ["a.b.c", "z"]);
        assert!(Arc::ptr_eq(&repeated.fields[0].0, &seen[0]));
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
        assert_eq!(root.materialize(1).to_value(), json!({"x": 1}));
        assert_eq!(root.materialize(2).to_value(), json!(5));
    }
}
