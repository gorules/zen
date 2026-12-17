use crate::compiled::host::graph::walker::GraphWalker;
use crate::compiled::leaf::{Bits, ColumnBuilder, Leaf, Mask};
use crate::compiled::merge::Merge;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::Binding;
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;
use zen_types::variable::{Shape as MapShape, VariableMap};

pub(crate) type Col = Rc<[Variable]>;
type Segments = SmallVec<[Symbol; 1]>;
type Parts<'a> = (Option<Col>, Vec<Layer<'a>>, Vec<(Arc<str>, Leaf<'a>)>);

enum Nest {
    Leaf(Symbol, usize),
    Branch(Symbol, Nested),
}

struct Nested {
    nodes: Vec<Nest>,
    keys: Option<Rc<MapShape>>,
}

impl Nested {
    fn of(segments: &[Segments], items: &[usize], depth: usize) -> Option<Nested> {
        let nodes = Nest::of(segments, items, depth)?;
        let mut map = VariableMap::with_capacity(nodes.len());
        nodes.iter().for_each(|node| {
            map.insert(node.key().clone(), Variable::Null);
        });
        let keys = map.shape().cloned();
        Some(Nested { nodes, keys })
    }
}

impl Nest {
    fn key(&self) -> &Symbol {
        match self {
            Nest::Leaf(key, _) | Nest::Branch(key, _) => key,
        }
    }

    fn of(segments: &[Segments], items: &[usize], depth: usize) -> Option<Vec<Nest>> {
        let mut nodes: Vec<Nest> = Vec::new();
        let mut seen: ahash::HashSet<&Symbol> = ahash::HashSet::default();
        let mut start = 0;
        while start < items.len() {
            let key = segments[items[start]].get(depth)?;
            let end = (start..items.len())
                .find(|&at| segments[items[at]].get(depth) != Some(key))
                .unwrap_or(items.len());
            if (start > 0 || end < items.len()) && !seen.insert(key) {
                return None;
            }
            let group = &items[start..end];
            let leaf = group
                .iter()
                .any(|&index| segments[index].len() == depth + 1);
            match (leaf, group) {
                (true, [index]) => nodes.push(Nest::Leaf(key.clone(), *index)),
                (true, _) => return None,
                (false, _) => nodes.push(Nest::Branch(
                    key.clone(),
                    Nested::of(segments, group, depth + 1)?,
                )),
            }
            start = end;
        }
        Some(nodes)
    }
}

struct Derived {
    nest: Option<Nested>,
    tops: Box<[(Symbol, Box<[usize]>)]>,
}

impl Derived {
    fn of(segments: &[Segments]) -> Derived {
        // The cached tree is walked recursively for every observed row.
        // Deep paths use Layer::insert, which walks segments iteratively.
        const MAX_CACHED_DEPTH: usize = 128;
        let nest = if segments.iter().all(|path| path.len() <= MAX_CACHED_DEPTH) {
            Nested::of(segments, &(0..segments.len()).collect::<Vec<_>>(), 0)
        } else {
            None
        };
        let mut tops: Vec<(Symbol, Vec<usize>)> = Vec::new();
        for (index, parts) in segments.iter().enumerate() {
            let Some(top) = parts.first() else {
                continue;
            };
            match tops.iter_mut().find(|(key, _)| key == top) {
                Some((_, under)) => under.push(index),
                None => tops.push((top.clone(), vec![index])),
            }
        }
        Derived {
            nest,
            tops: tops
                .into_iter()
                .map(|(top, under)| (top, under.into_boxed_slice()))
                .collect(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Layer<'a> {
    derived: Rc<OnceCell<Derived>>,
    pub paths: Arc<[Arc<str>]>,
    segments: Rc<[Segments]>,
    pub columns: Rc<[Leaf<'a>]>,
    pub present: Option<Rc<[Mask<'a>]>>,
    pub flat: bool,
    origin: Rc<()>,
}

impl<'a> Layer<'a> {
    pub fn new(
        paths: Arc<[Arc<str>]>,
        columns: Vec<Leaf<'a>>,
        present: Option<Vec<Mask<'a>>>,
    ) -> Layer<'a> {
        let flat = paths.iter().all(|p| !p.contains('.'));
        let segments: Rc<[Segments]> = paths
            .iter()
            .map(|p| p.split('.').map(Symbol::from).collect())
            .collect();
        Layer {
            derived: Rc::new(OnceCell::new()),
            paths,
            segments,
            columns: columns.into(),
            present: present.map(Rc::from),
            flat,
            origin: Rc::new(()),
        }
    }

    fn derived(&self) -> &Derived {
        self.derived.get_or_init(|| Derived::of(&self.segments))
    }

    fn nest(&self) -> Option<&Nested> {
        self.derived().nest.as_ref()
    }

    pub fn tops(&self) -> impl Iterator<Item = &Symbol> {
        self.derived().tops.iter().map(|(top, _)| top)
    }

    pub fn null_free(&self, row: usize) -> bool {
        (0..self.columns.len()).all(|index| !self.has(index, row) || !self.columns[index].null(row))
    }

    pub fn overlaps(&self, other: &Layer<'_>) -> bool {
        let under = |path: &str, prefix: &str| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        self.paths
            .iter()
            .any(|a| other.paths.iter().any(|b| under(a, b) || under(b, a)))
    }

    fn has(&self, index: usize, row: usize) -> bool {
        self.present.as_ref().is_none_or(|p| p[index].get(row))
    }

    fn object(&self, row: usize) -> Variable {
        if let Some(nest) = self.nest() {
            return Variable::from_object(
                self.nested(nest, row)
                    .unwrap_or_else(|| VariableMap::with_capacity(0)),
            );
        }
        match self.flat {
            true => {
                let mut map = VariableMap::with_capacity(self.segments.len());
                for (i, (key, column)) in self.segments.iter().zip(self.columns.iter()).enumerate()
                {
                    if self.has(i, row) {
                        map.insert(key[0].clone(), column.shared(row));
                    }
                }
                Variable::from_object(map)
            }
            false => {
                let object = Variable::empty_object();
                for (i, (segments, column)) in
                    self.segments.iter().zip(self.columns.iter()).enumerate()
                {
                    if self.has(i, row) {
                        Self::insert(&object, segments, column.shared(row));
                    }
                }
                object
            }
        }
    }

    fn nested(&self, nested: &Nested, row: usize) -> Option<VariableMap> {
        let values: SmallVec<[Option<Variable>; 8]> = nested
            .nodes
            .iter()
            .map(|node| match node {
                Nest::Leaf(_, index) => self
                    .has(*index, row)
                    .then(|| self.columns[*index].shared(row)),
                Nest::Branch(_, children) => self.nested(children, row).map(Variable::from_object),
            })
            .collect();
        if let (Some(keys), true) = (&nested.keys, values.iter().all(Option::is_some)) {
            return Some(VariableMap::from_shape(
                keys.clone(),
                values.into_iter().flatten(),
            ));
        }
        let mut map: Option<VariableMap> = None;
        for (node, value) in nested.nodes.iter().zip(values) {
            if let Some(value) = value {
                map.get_or_insert_with(|| VariableMap::with_capacity(nested.nodes.len()))
                    .insert(node.key().clone(), value);
            }
        }
        map
    }

    fn insert(target: &Variable, segments: &[Symbol], value: Variable) {
        let Some((last, head)) = segments.split_last() else {
            return;
        };
        let mut current = target.shallow_clone();
        for part in head {
            let Variable::Object(object) = &current else {
                return;
            };
            let existing = object.borrow().get(part).map(|found| found.depth_clone(1));
            let next = existing.unwrap_or_else(Variable::empty_object);
            object
                .borrow_mut()
                .insert(part.clone(), next.shallow_clone());
            current = next;
        }
        if let Variable::Object(object) = current {
            object.borrow_mut().insert(last.clone(), value);
        }
    }

    fn put(current: &mut VariableMap, key: &Symbol, value: &Variable) {
        match value {
            Variable::Null => {
                current.remove(key);
            }
            Variable::Object(_) => {
                let merged = match current.get(key) {
                    Some(existing @ Variable::Object(_)) => existing.merge_nested(value),
                    _ => value.clone(),
                };
                current.insert(key.clone(), merged);
            }
            _ => {
                current.insert(key.clone(), value.clone());
            }
        }
    }

    fn under(&self, top: &str) -> Cow<'_, [usize]> {
        if !top.contains('.') {
            return Cow::Borrowed(
                self.derived()
                    .tops
                    .iter()
                    .find(|(key, _)| key.as_str() == top)
                    .map_or(&[][..], |(_, under)| &under[..]),
            );
        }
        Cow::Owned(
            self.paths
                .iter()
                .enumerate()
                .filter(|(_, path)| DotPath::within(path, top))
                .map(|(i, _)| i)
                .collect(),
        )
    }

    fn present(&self, nested: &Nested, row: usize) -> bool {
        nested.nodes.iter().any(|node| match node {
            Nest::Leaf(_, index) => self.has(*index, row),
            Nest::Branch(_, nested) => self.present(nested, row),
        })
    }

    fn nulled(&self, nested: &Nested, row: usize) -> bool {
        nested.nodes.iter().any(|node| match node {
            Nest::Leaf(_, index) => self.has(*index, row) && self.columns[*index].null(row),
            Nest::Branch(_, nested) => self.nulled(nested, row),
        })
    }

    fn fresh(&self, nested: &Nested, row: usize) -> Option<Variable> {
        match self.nulled(nested, row) {
            true => None,
            false => self.nested(nested, row).map(Variable::from_object),
        }
    }

    fn patched(&self, before: &Variable, nested: &Nested, row: usize) -> Option<Variable> {
        let Variable::Object(map) = before else {
            return None;
        };
        let mut map = map.borrow().clone();
        for node in &nested.nodes {
            let (key, value) = match node {
                Nest::Leaf(key, index) => {
                    if !self.has(*index, row) {
                        continue;
                    }
                    let value = self.columns[*index].shared(row);
                    let merges = matches!(
                        (&value, map.get(key)),
                        (Variable::Object(_), Some(Variable::Object(_)))
                    );
                    if merges || matches!(value, Variable::Null) {
                        return None;
                    }
                    (key, value)
                }
                Nest::Branch(key, nested) => {
                    if !self.present(nested, row) {
                        continue;
                    }
                    let value = match map.get(key) {
                        Some(existing @ Variable::Object(_)) => {
                            self.patched(existing, nested, row)?
                        }
                        _ => self.fresh(nested, row)?,
                    };
                    (key, value)
                }
            };
            map.insert(key.clone(), value);
        }
        Some(Variable::from_object(map))
    }

    fn object_key(&self, row: usize, top: &str, under: &[usize]) -> Option<Variable> {
        if let [index] = under {
            if self.paths[*index].as_ref() == top {
                return self
                    .has(*index, row)
                    .then(|| self.columns[*index].shared(row));
            }
        }
        if let Some(nest) = self.nest() {
            let found = nest.nodes.iter().find_map(|node| match node {
                Nest::Branch(key, children) if key.as_str() == top => Some(children),
                _ => None,
            });
            if let Some(children) = found {
                return self.nested(children, row).map(Variable::from_object);
            }
        }
        let object = Variable::empty_object();
        let mut any = false;
        for &i in under {
            if self.has(i, row) {
                Self::insert(&object, &self.segments[i], self.columns[i].shared(row));
                any = true;
            }
        }
        match any {
            true => object
                .as_object()
                .and_then(|m| m.borrow().get_str(top).cloned()),
            false => None,
        }
    }

    pub fn put_with(
        &self,
        row: usize,
        top: &str,
        before: impl FnOnce() -> Option<Option<Variable>>,
    ) -> Option<Option<Variable>> {
        self.put_under(row, top, &self.under(top), before)
    }

    fn put_under(
        &self,
        row: usize,
        top: &str,
        under: &[usize],
        before: impl FnOnce() -> Option<Option<Variable>>,
    ) -> Option<Option<Variable>> {
        if under.is_empty() {
            return before();
        }
        match self.object_key(row, top, under) {
            None => before(),
            Some(Variable::Null) => Some(None),
            Some(value @ Variable::Object(_)) => Some(match before()? {
                Some(existing @ Variable::Object(_)) => Some(existing.merge_nested(&value)),
                _ => Some(value),
            }),
            Some(value) => Some(Some(value)),
        }
    }

    pub fn sets_key(&self, row: usize, top: &str) -> Option<bool> {
        self.key_null(row, top, &self.under(top)).map(|null| !null)
    }

    fn key_null(&self, row: usize, top: &str, under: &[usize]) -> Option<bool> {
        if under.is_empty() {
            return None;
        }
        if let [index] = under {
            if self.paths[*index].as_ref() == top {
                return self
                    .has(*index, row)
                    .then(|| self.columns[*index].null(row));
            }
        }
        if let Some(nest) = self.nest() {
            let found = nest.nodes.iter().find_map(|node| match node {
                Nest::Branch(key, children) if key.as_str() == top => Some(children),
                _ => None,
            });
            if let Some(children) = found {
                return self.nest_present(&children.nodes, row).then_some(false);
            }
        }
        self.object_key(row, top, under)
            .map(|value| matches!(value, Variable::Null))
    }

    fn nest_present(&self, nodes: &[Nest], row: usize) -> bool {
        nodes.iter().any(|node| match node {
            Nest::Leaf(_, index) => self.has(*index, row),
            Nest::Branch(_, children) => self.nest_present(&children.nodes, row),
        })
    }

    fn apply(&self, row: usize, current: &mut VariableMap) {
        match self.flat {
            true => {
                for (i, (key, column)) in self.segments.iter().zip(self.columns.iter()).enumerate()
                {
                    if self.has(i, row) {
                        Self::put(current, &key[0], &column.shared(row));
                    }
                }
            }
            false => {
                if let Variable::Object(map) = self.object(row) {
                    for (key, value) in map.borrow().iter() {
                        Self::put(current, key, value);
                    }
                }
            }
        }
    }

    fn gather(&self, positions: &Rc<[usize]>) -> Layer<'a> {
        Layer {
            paths: self.paths.clone(),
            derived: self.derived.clone(),
            segments: self.segments.clone(),
            columns: self.columns.iter().map(|c| c.pick(positions)).collect(),
            present: self
                .present
                .as_ref()
                .map(|masks| masks.iter().map(|m| m.pick(positions)).collect()),
            flat: self.flat,
            origin: self.origin.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Presence<'a> {
    Valued,
    All,
    Mask(Mask<'a>),
}

impl<'a> Presence<'a> {
    fn at(&self, leaf: &Leaf, row: usize) -> bool {
        match self {
            Presence::Valued => !leaf.null(row),
            Presence::All => true,
            Presence::Mask(mask) => mask.get(row),
        }
    }

    fn pick(&self, positions: &Rc<[usize]>) -> Presence<'a> {
        match self {
            Presence::Mask(mask) => Presence::Mask(mask.pick(positions)),
            other => other.clone(),
        }
    }

    fn mask(&self, leaf: &Leaf, rows: usize) -> Rc<[u64]> {
        match self {
            Presence::Mask(mask) => mask.dense(rows),
            Presence::All => Bits::ones(rows).into(),
            Presence::Valued => leaf.valued(rows).into(),
        }
    }
}

#[derive(Clone)]
pub(crate) enum Shape<'a> {
    Plain(Col),
    Patched {
        base: Option<Col>,
        layers: Rc<[Layer<'a>]>,
        leaves: Rc<[(Arc<str>, Leaf<'a>)]>,
        nulls: Option<Rc<[u64]>>,
        presence: Option<Rc<[Presence<'a>]>>,
    },
}

pub(crate) enum Read {
    Leaf(usize),
    Base,
    Whole,
}

pub(crate) struct Data<'a> {
    pub rows: Rc<[usize]>,
    pub shape: Shape<'a>,
    whole: Option<Rc<OnceCell<Col>>>,
    origin: Option<Rc<Data<'a>>>,
    tops: RefCell<Vec<(Arc<str>, Col)>>,
}

impl<'a> Data<'a> {
    pub fn plain(rows: Rc<[usize]>, values: Col) -> Data<'a> {
        Data::with_shape(rows, Shape::Plain(values))
    }

    fn with_shape(rows: Rc<[usize]>, shape: Shape<'a>) -> Data<'a> {
        Data {
            rows,
            whole: matches!(shape, Shape::Patched { .. }).then(Rc::default),
            shape,
            origin: None,
            tops: RefCell::new(Vec::new()),
        }
    }

    pub fn seed(&self, values: Col) {
        if let Some(whole) = &self.whole {
            let _ = whole.set(values);
        }
    }

    fn whole(&self) -> Option<&Col> {
        match (&self.shape, &self.whole) {
            (Shape::Plain(values), _) => Some(values),
            (_, whole) => whole.as_ref()?.get(),
        }
    }

    pub fn copied(&self) -> Data<'a> {
        Data {
            whole: self.whole.clone(),
            origin: self.origin.clone(),
            ..Data::with_shape(self.rows.clone(), self.shape.clone())
        }
    }

    pub fn single(&self) -> bool {
        match &self.shape {
            Shape::Plain(values) => values
                .iter()
                .all(|v| matches!(v, Variable::Object(_) | Variable::Array(_))),
            Shape::Patched { nulls, .. } => nulls.is_none(),
        }
    }

    pub fn pick(column: &Col, positions: &[usize]) -> Col {
        positions.iter().map(|&i| column[i].clone()).collect()
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn gather(pieces: &[Rc<Data<'a>>], rows: &Rc<[usize]>) -> Data<'a> {
        if let [single] = pieces {
            if Rc::ptr_eq(&single.rows, rows) || single.rows == *rows {
                return Data {
                    whole: single.whole.clone(),
                    origin: single.origin.clone(),
                    ..Data::with_shape(rows.clone(), single.shape.clone())
                };
            }
        }
        let span = pieces
            .iter()
            .filter_map(|piece| piece.rows.last())
            .chain(rows.last())
            .max()
            .map_or(0, |m| m + 1);
        let mut table: Vec<(usize, usize)> = vec![(usize::MAX, 0); span];
        for (p, piece) in pieces.iter().enumerate() {
            for (i, &row) in piece.rows.iter().enumerate() {
                if table[row].0 == usize::MAX {
                    table[row] = (p, i);
                }
            }
        }
        let located: Vec<(usize, usize)> = rows.iter().map(|&row| table[row]).collect();
        let single = located
            .iter()
            .all(|(p, _)| *p == located.first().map_or(0, |l| l.0));
        match (single, located.first()) {
            (true, Some(&(piece, _))) if piece != usize::MAX => {
                let positions: Vec<usize> = located.iter().map(|(_, i)| *i).collect();
                Data::with_shape(rows.clone(), pieces[piece].shape_at(&positions))
            }
            _ => Self::concat(pieces, &located, rows).unwrap_or_else(|| {
                let values: Col = located
                    .iter()
                    .map(|&(p, i)| match pieces.get(p) {
                        Some(piece) => piece.materialize_row(i),
                        None => Variable::Null,
                    })
                    .collect();
                Data::plain(rows.clone(), values)
            }),
        }
    }

    fn concat(
        pieces: &[Rc<Data<'a>>],
        located: &[(usize, usize)],
        rows: &Rc<[usize]>,
    ) -> Option<Data<'a>> {
        let shapes = pieces
            .iter()
            .map(|piece| match &piece.shape {
                Shape::Patched {
                    base: None,
                    leaves,
                    presence: Some(presence),
                    nulls,
                    ..
                } if piece.patchable() => Some((leaves, presence, nulls)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let (first, _, _) = shapes.first()?;
        let same = shapes.iter().all(|(leaves, _, _)| {
            leaves.len() == first.len()
                && leaves
                    .iter()
                    .zip(first.iter())
                    .all(|((a, _), (b, _))| a == b)
        });
        if !same {
            return None;
        }
        let count = located.len();
        let nulls = Bits::of(count, |row| {
            let (p, i) = located[row];
            match shapes.get(p) {
                Some((_, _, nulls)) => nulls.as_ref().is_some_and(|n| Bits::get(n, i)),
                None => true,
            }
        });
        let mut columns = Vec::with_capacity(first.len());
        let mut present = Vec::with_capacity(first.len());
        let shared: Rc<[(usize, usize)]> = located.iter().copied().collect();
        for k in 0..first.len() {
            let mask = Bits::of(count, |row| {
                let (p, i) = located[row];
                shapes
                    .get(p)
                    .is_some_and(|(leaves, presence, _)| presence[k].at(&leaves[k].1, i))
            });
            let sources = shapes
                .iter()
                .map(|(leaves, _, _)| leaves[k].1.clone())
                .collect();
            columns.push(Leaf::stitched(sources, shared.clone()));
            present.push(Mask::Bits(mask.into()));
        }
        let layer = Layer::new(
            first.iter().map(|(path, _)| path.clone()).collect(),
            columns,
            Some(present),
        );
        let nulls = (!Bits::none(&nulls)).then(|| Rc::from(nulls));
        Some(Data::record(rows, layer, nulls))
    }

    fn shape_at(&self, positions: &[usize]) -> Shape<'a> {
        let positions: Rc<[usize]> = positions.into();
        let positions = &positions;
        match &self.shape {
            Shape::Plain(values) => Shape::Plain(Self::pick(values, positions)),
            Shape::Patched {
                base,
                layers,
                leaves,
                nulls,
                presence,
            } => Shape::Patched {
                base: base.as_ref().map(|b| Self::pick(b, positions)),
                layers: layers.iter().map(|l| l.gather(positions)).collect(),
                leaves: leaves
                    .iter()
                    .map(|(p, c)| (p.clone(), c.pick(positions)))
                    .collect(),
                nulls: nulls.as_ref().map(|n| Bits::gather(n, positions).into()),
                presence: presence
                    .as_ref()
                    .map(|p| p.iter().map(|x| x.pick(positions)).collect()),
            },
        }
    }

    fn nulled(&self, row: usize) -> bool {
        matches!(&self.shape, Shape::Patched { nulls: Some(nulls), .. } if Bits::get(nulls, row))
    }

    fn leaf_states(&self, index: usize, count: usize) -> Vec<u32> {
        let Shape::Patched {
            presence, leaves, ..
        } = &self.shape
        else {
            return vec![3; count];
        };
        let leaf = &leaves[index].1;
        let valued = leaf.valued(leaf.len());
        (0..count)
            .map(|row| {
                if self.nulled(row) {
                    return 0;
                }
                let null = !Bits::get(&valued, row);
                let present = match presence.as_ref().map(|presence| &presence[index]) {
                    None => return 3 - u32::from(!null),
                    Some(Presence::Valued) => !null,
                    Some(Presence::All) => true,
                    Some(Presence::Mask(mask)) => mask.get(row),
                };
                match (present, null) {
                    (false, _) => 0,
                    (true, true) => 1,
                    (true, false) => 2,
                }
            })
            .collect()
    }

    fn leaf_state(&self, index: usize, row: usize) -> u32 {
        let Shape::Patched {
            presence, leaves, ..
        } = &self.shape
        else {
            return 3;
        };
        if self.nulled(row) {
            return 0;
        }
        let leaf = &leaves[index].1;
        match (presence, leaf.null(row)) {
            (None, true) => 3,
            (None, false) => 2,
            (Some(presence), null) => match (presence[index].at(leaf, row), null) {
                (false, _) => 0,
                (true, true) => 1,
                (true, false) => 2,
            },
        }
    }

    pub fn key(&self, row: usize, top: &str) -> Option<Option<Variable>> {
        if let Some(whole) = self.whole() {
            return Self::field(&whole[row], top);
        }
        self.key_under(row, top, &self.unders(top))
    }

    pub fn has_key(&self, row: usize, top: &str) -> Option<bool> {
        let contains = |value: &Variable| match value {
            Variable::Object(map) => Some(map.borrow().contains_key_str(top)),
            _ => None,
        };
        if let Some(whole) = self.whole() {
            return contains(&whole[row]);
        }
        if self.nulled(row) {
            return None;
        }
        match &self.shape {
            Shape::Plain(values) => contains(&values[row]),
            Shape::Patched { base, layers, .. } => {
                let mut layers = layers.iter();
                let mut exists = match base.as_ref().map(|b| &b[row]) {
                    Some(value @ Variable::Object(_)) => contains(value)?,
                    _ => layers
                        .next()
                        .is_some_and(|first| first.key_null(row, top, &first.under(top)).is_some()),
                };
                for layer in layers {
                    if let Some(set) = layer.sets_key(row, top) {
                        exists = set;
                    }
                }
                Some(exists)
            }
        }
    }

    fn unders(&self, top: &str) -> Vec<Cow<'_, [usize]>> {
        match &self.shape {
            Shape::Plain(_) => Vec::new(),
            Shape::Patched { layers, .. } => layers.iter().map(|layer| layer.under(top)).collect(),
        }
    }

    fn field(value: &Variable, top: &str) -> Option<Option<Variable>> {
        match value {
            Variable::Object(map) => Some(map.borrow().get_str(top).cloned()),
            _ => None,
        }
    }

    fn key_under(
        &self,
        row: usize,
        top: &str,
        under: &[Cow<'_, [usize]>],
    ) -> Option<Option<Variable>> {
        if self.nulled(row) {
            return None;
        }
        match &self.shape {
            Shape::Plain(values) => Self::field(&values[row], top),
            Shape::Patched { base, layers, .. } => {
                let mut layers = layers.iter().zip(under);
                let mut current = match base.as_ref().map(|b| &b[row]) {
                    Some(value @ Variable::Object(_)) => Self::field(value, top)?,
                    _ => layers
                        .next()
                        .and_then(|(first, under)| first.object_key(row, top, under)),
                };
                for (layer, under) in layers {
                    let before = current;
                    current = layer.put_under(row, top, under, || Some(before))?;
                }
                Some(current)
            }
        }
    }

    pub fn sole(&self, row: usize) -> Option<&Layer<'a>> {
        if self.whole().is_some() || self.nulled(row) {
            return None;
        }
        match &self.shape {
            Shape::Patched {
                base: None, layers, ..
            } => match &**layers {
                [layer] => Some(layer),
                _ => None,
            },
            Shape::Plain(_) | Shape::Patched { .. } => None,
        }
    }

    pub fn stored(&self, row: usize) -> Option<Variable> {
        self.whole().map(|whole| whole[row].clone())
    }

    pub fn materialize_row(&self, row: usize) -> Variable {
        if let Some(whole) = self.whole() {
            return whole[row].clone();
        }
        if self.nulled(row) {
            return Variable::Null;
        }
        match &self.shape {
            Shape::Plain(values) => values[row].clone(),
            Shape::Patched { base, layers, .. } => {
                let mut layers = layers.iter();
                let mut current = match base.as_ref().map(|b| &b[row]) {
                    Some(Variable::Object(map)) => map.borrow().clone(),
                    _ => match layers.next() {
                        Some(first) => match first.object(row) {
                            Variable::Object(map) => map.borrow().clone(),
                            _ => VariableMap::default(),
                        },
                        None => VariableMap::default(),
                    },
                };
                current.reserve(layers.as_slice().iter().map(|l| l.segments.len()).sum());
                for layer in layers {
                    layer.apply(row, &mut current);
                }
                Variable::from_object(current)
            }
        }
    }

    pub fn object(&self, row: usize) -> bool {
        match (self.whole(), &self.shape) {
            (Some(whole), _) => matches!(whole[row], Variable::Object(_)),
            (None, Shape::Plain(values)) => matches!(values[row], Variable::Object(_)),
            (None, Shape::Patched { .. }) => !self.nulled(row),
        }
    }

    pub fn container(&self, row: usize) -> bool {
        match &self.shape {
            _ if self.whole().is_some() => self.whole().is_some_and(|whole| {
                matches!(whole[row], Variable::Object(_) | Variable::Array(_))
            }),
            Shape::Plain(values) => matches!(values[row], Variable::Object(_) | Variable::Array(_)),
            Shape::Patched { .. } => !self.nulled(row),
        }
    }

    pub fn extends(&self, input: &Data<'a>) -> Option<&Layer<'a>> {
        let Shape::Patched {
            base,
            layers,
            nulls: None,
            ..
        } = &self.shape
        else {
            return None;
        };
        let (last, head) = layers.split_last()?;
        let same = |a: &Layer<'a>, b: &Layer<'a>| {
            Rc::ptr_eq(&a.columns, &b.columns) || a.paths.is_empty() && b.paths.is_empty()
        };
        match &input.shape {
            Shape::Plain(values) => {
                let based = base.as_ref().is_some_and(|b| Rc::ptr_eq(b, values));
                (based && head.is_empty()).then_some(last)
            }
            Shape::Patched {
                base: before,
                layers: earlier,
                ..
            } => {
                let based = match (base, before) {
                    (None, None) => true,
                    (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                    _ => false,
                };
                (based
                    && head.len() == earlier.len()
                    && head.iter().zip(earlier.iter()).all(|(a, b)| same(a, b)))
                .then_some(last)
            }
        }
    }

    pub fn apply(layer: &Layer<'a>, row: usize, before: &Variable) -> Option<Variable> {
        let Variable::Object(_) = before else {
            return None;
        };
        Some(before.clone().patch_value(&layer.object(row)))
    }

    pub fn partial(&self, path: &str) -> Leaf<'a> {
        Leaf::Any(self.subtree(path))
    }

    pub fn subtree(&self, path: &str) -> Col {
        let top = path.split('.').next().unwrap_or(path);
        let rest = DotPath::tail(path, top);
        let column = self.top(top);
        match rest {
            None => column,
            Some(rest) => column
                .iter()
                .map(|value| Self::lookup(value, rest).unwrap_or(Variable::Null))
                .collect(),
        }
    }

    fn top(&self, top: &str) -> Col {
        if let Some((_, column)) = self
            .tops
            .borrow()
            .iter()
            .find(|(key, _)| key.as_ref() == top)
        {
            return column.clone();
        }
        let column: Col = match (self.whole(), &self.shape) {
            (Some(whole), _) => whole
                .iter()
                .map(|v| Self::lookup(v, top).unwrap_or(Variable::Null))
                .collect(),
            (None, Shape::Plain(values)) => values
                .iter()
                .map(|v| Self::lookup(v, top).unwrap_or(Variable::Null))
                .collect(),
            (None, Shape::Patched { .. }) => {
                let under = self.unders(top);
                (0..self.len())
                    .map(|row| {
                        self.key_under(row, top, &under)
                            .flatten()
                            .unwrap_or(Variable::Null)
                    })
                    .collect()
            }
        };
        self.tops
            .borrow_mut()
            .push((Arc::from(top), column.clone()));
        column
    }

    pub fn materialized(&self) -> Col {
        let build = || {
            crate::compiled::census::Census::movement(
                "graph object slots",
                self.len(),
                self.len() * std::mem::size_of::<Variable>(),
            );
            match &self.origin {
                Some(origin) => {
                    let before = origin.materialized();
                    (0..self.len())
                        .map(|row| match origin.nulled(row) {
                            true => self.materialize_row(row),
                            false => before[row].clone(),
                        })
                        .collect()
                }
                None => (0..self.len()).map(|r| self.materialize_row(r)).collect(),
            }
        };
        match (self.whole(), &self.whole) {
            (Some(whole), _) => whole.clone(),
            (None, Some(whole)) => whole.get_or_init(build).clone(),
            (None, None) => build(),
        }
    }

    fn read(leaves: &[(Arc<str>, Leaf)], path: &str) -> Read {
        if leaves.iter().any(|(leaf, _)| DotPath::nested(leaf, path)) {
            return Read::Whole;
        }
        match leaves.iter().rposition(|(leaf, _)| leaf.as_ref() == path) {
            Some(index) => Read::Leaf(index),
            None => Read::Base,
        }
    }

    pub fn lookup(value: &Variable, path: &str) -> Option<Variable> {
        path.split('.')
            .try_fold(value.clone(), |current, key| match current {
                Variable::Object(map) => map.borrow().get_str(key).cloned(),
                _ => None,
            })
    }

    fn resolve(&self, path: &str, row: usize) -> Variable {
        match &self.shape {
            Shape::Plain(values) => Self::lookup(&values[row], path).unwrap_or(Variable::Null),
            Shape::Patched { base, leaves, .. } => match Self::read(leaves, path) {
                Read::Leaf(index) => leaves[index].1.shared(row),
                Read::Base => base
                    .as_ref()
                    .and_then(|b| Self::lookup(&b[row], path))
                    .unwrap_or(Variable::Null),
                Read::Whole => {
                    Self::lookup(&self.materialize_row(row), path).unwrap_or(Variable::Null)
                }
            },
        }
    }

    pub fn merged(rows: &Rc<[usize]>, parents: Vec<Data<'a>>) -> Data<'a> {
        match parents.len() {
            0 => Data::plain(
                rows.clone(),
                (0..rows.len()).map(|_| Variable::empty_object()).collect(),
            ),
            1 => {
                let Some(single) = parents.into_iter().next() else {
                    return Data::plain(rows.clone(), Rc::from(Vec::new()));
                };
                match &single.shape {
                    Shape::Plain(values) => {
                        let containers = values
                            .iter()
                            .all(|v| matches!(v, Variable::Object(_) | Variable::Array(_)));
                        match containers {
                            true => single,
                            false => Data::plain(
                                rows.clone(),
                                values
                                    .iter()
                                    .map(|v| match v {
                                        Variable::Object(_) | Variable::Array(_) => v.clone(),
                                        _ => Variable::empty_object(),
                                    })
                                    .collect(),
                            ),
                        }
                    }
                    Shape::Patched { nulls: None, .. } => single,
                    Shape::Patched {
                        base,
                        layers,
                        leaves,
                        presence,
                        ..
                    } => {
                        let shape = Shape::Patched {
                            base: base.clone(),
                            layers: layers.clone(),
                            leaves: leaves.clone(),
                            nulls: None,
                            presence: presence.clone(),
                        };
                        Data {
                            origin: Some(Rc::new(single)),
                            ..Data::with_shape(rows.clone(), shape)
                        }
                    }
                }
            }
            _ if parents.iter().all(Data::patchable) && !Self::aliased(&parents) => {
                let mut parents = parents.into_iter();
                let mut head = match parents.next() {
                    Some(first) => Data::merged(rows, vec![first]),
                    None => Data::empty(rows),
                };
                for parent in parents {
                    if let Some(layer) = parent.patch() {
                        head = head.layered(layer);
                    }
                }
                head
            }
            _ => {
                let materialized = Self::shared(&parents);
                let values: Col = (0..rows.len())
                    .map(|row| GraphWalker::merge_values(materialized.iter().map(|m| &m[row])))
                    .collect();
                Data::plain(rows.clone(), values)
            }
        }
    }

    fn lineage(&self) -> (Option<&Col>, &[Layer<'a>]) {
        match &self.shape {
            Shape::Plain(values) => (Some(values), &[]),
            Shape::Patched { base, layers, .. } => (base.as_ref(), layers),
        }
    }

    fn common(&self, other: &Data<'a>) -> Option<usize> {
        let ((base, layers), (other_base, other_layers)) = (self.lineage(), other.lineage());
        let based = match (base, other_base) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                Rc::ptr_eq(a, b)
                    || a.len() == b.len()
                        && a.iter().zip(b.iter()).all(|pair| match pair {
                            (Variable::Object(a), Variable::Object(b)) => Rc::ptr_eq(a, b),
                            (Variable::Array(a), Variable::Array(b)) => Rc::ptr_eq(a, b),
                            _ => false,
                        })
            }
            _ => false,
        };
        if !based {
            return None;
        }
        let depth = layers
            .iter()
            .zip(other_layers)
            .take_while(|(a, b)| Rc::ptr_eq(&a.origin, &b.origin))
            .count();
        (base.is_some() || depth > 0).then_some(depth)
    }

    fn nullable(&self) -> bool {
        let Shape::Patched {
            leaves,
            presence: Some(presence),
            ..
        } = &self.shape
        else {
            return true;
        };
        let rows = self.len();
        leaves
            .iter()
            .zip(presence.iter())
            .any(|((_, leaf), present)| {
                leaf.objects()
                    || !matches!(present, Presence::Valued)
                        && present
                            .mask(leaf, rows)
                            .iter()
                            .zip(leaf.valued(rows).iter())
                            .any(|(p, v)| p & !v != 0)
            })
    }

    fn aliased(parents: &[Data<'a>]) -> bool {
        parents.iter().enumerate().skip(1).any(|(at, parent)| {
            parents[..at]
                .iter()
                .any(|earlier| parent.common(earlier).is_some())
                && parent.nullable()
        })
    }

    pub fn shared(parents: &[Data<'a>]) -> Vec<Col> {
        let count = parents.first().map_or(0, Data::len);
        let mut chains: Vec<Option<Vec<Col>>> = Vec::with_capacity(parents.len());
        let mut out = Vec::with_capacity(parents.len());
        for (at, parent) in parents.iter().enumerate() {
            let mut best: Option<(usize, usize)> = None;
            for (other, earlier) in parents[..at].iter().enumerate() {
                if let Some(depth) = parent.common(earlier) {
                    if best.is_none_or(|(found, _)| depth > found) {
                        best = Some((depth, other));
                    }
                }
            }
            let later = parents[at + 1..]
                .iter()
                .any(|next| next.common(parent).is_some());
            if best.is_none() && !later {
                out.push(parent.materialized());
                chains.push(None);
                continue;
            }
            let (base, layers) = parent.lineage();
            let mut chain: Vec<Col> = Vec::with_capacity(layers.len() + 1);
            match best.and_then(|(depth, other)| Some((depth, chains[other].as_ref()?))) {
                Some((depth, from)) => chain.extend(from[..=depth].iter().cloned()),
                None => chain.push(match base {
                    Some(base) => base.clone(),
                    None => (0..count).map(|_| Variable::Null).collect(),
                }),
            }
            for layer in &layers[chain.len() - 1..] {
                let Some(before) = chain.last() else {
                    break;
                };
                let next: Col = (0..count)
                    .map(|row| match &before[row] {
                        value @ Variable::Object(_) => {
                            value.clone().patch_value(&layer.object(row))
                        }
                        _ => layer.object(row),
                    })
                    .collect();
                chain.push(next);
            }
            let last = chain
                .last()
                .cloned()
                .unwrap_or_else(|| parent.materialized());
            out.push(match &parent.shape {
                Shape::Patched {
                    nulls: Some(nulls), ..
                } => (0..count)
                    .map(|row| match Bits::get(nulls, row) {
                        true => Variable::Null,
                        false => last[row].clone(),
                    })
                    .collect(),
                _ => last,
            });
            chains.push(Some(chain));
        }
        out
    }

    pub fn empty(rows: &Rc<[usize]>) -> Data<'a> {
        Data::with_shape(
            rows.clone(),
            Shape::Patched {
                base: None,
                layers: Rc::from(Vec::new()),
                leaves: Rc::from(Vec::new()),
                nulls: None,
                presence: Some(Rc::from(Vec::new())),
            },
        )
    }

    pub fn patchable(&self) -> bool {
        match &self.shape {
            Shape::Patched {
                base: None,
                leaves,
                presence: Some(_),
                ..
            } => !leaves
                .iter()
                .any(|(a, _)| leaves.iter().any(|(b, _)| DotPath::under(b, a))),
            _ => false,
        }
    }

    pub fn patch(&self) -> Option<Layer<'a>> {
        let Shape::Patched {
            base: None,
            leaves,
            presence: Some(presence),
            nulls,
            ..
        } = &self.shape
        else {
            return None;
        };
        let rows = self.len();
        let masks: Vec<Mask<'a>> = leaves
            .iter()
            .zip(presence.iter())
            .map(|((_, leaf), p)| {
                let mask = p.mask(leaf, rows);
                Mask::Bits(match nulls {
                    Some(nulls) => mask.iter().zip(nulls.iter()).map(|(m, n)| m & !n).collect(),
                    None => mask,
                })
            })
            .collect();
        Some(Layer::new(
            leaves.iter().map(|(path, _)| path.clone()).collect(),
            leaves.iter().map(|(_, leaf)| leaf.clone()).collect(),
            Some(masks),
        ))
    }

    pub fn record(rows: &Rc<[usize]>, layer: Layer<'a>, nulls: Option<Rc<[u64]>>) -> Data<'a> {
        let leaves: Rc<[(Arc<str>, Leaf)]> = layer
            .paths
            .iter()
            .cloned()
            .zip(layer.columns.iter().cloned())
            .collect();
        let count = rows.len();
        let presence: Rc<[Presence]> = (0..layer.paths.len())
            .map(|index| match (&layer.present, &nulls) {
                (None, None) => Presence::All,
                (Some(masks), None) => Presence::Mask(masks[index].clone()),
                (present, Some(nulls)) => Presence::Mask(Mask::Bits(match present {
                    Some(masks) => masks[index]
                        .dense(count)
                        .iter()
                        .zip(nulls.iter())
                        .map(|(p, n)| p & !n)
                        .collect(),
                    None => {
                        let mut bits: Vec<u64> = nulls.iter().map(|n| !n).collect();
                        Bits::trim(&mut bits, count);
                        bits.into()
                    }
                })),
            })
            .collect();
        Data::with_shape(
            rows.clone(),
            Shape::Patched {
                base: None,
                layers: Rc::from(vec![layer]),
                leaves,
                nulls,
                presence: Some(presence),
            },
        )
    }

    pub fn layered(&self, layer: Layer<'a>) -> Data<'a> {
        let rows = &self.rows;
        let count = rows.len();
        let mut presence: Option<Vec<Presence<'a>>> = match &self.shape {
            Shape::Patched {
                base: None,
                presence: Some(p),
                ..
            } => Some(p.to_vec()),
            _ => None,
        };
        let (base, layers, leaves): Parts<'a> = match &self.shape {
            Shape::Plain(values) => {
                let objects = values.iter().all(|v| matches!(v, Variable::Object(_)));
                match objects {
                    true => (Some(values.clone()), Vec::new(), Vec::new()),
                    false => {
                        let merged: Col = (0..count)
                            .map(|row| values[row].clone().patch_value(&layer.object(row)))
                            .collect();
                        return Data::plain(rows.clone(), merged);
                    }
                }
            }
            Shape::Patched {
                base,
                layers,
                leaves,
                ..
            } => (base.clone(), layers.to_vec(), leaves.to_vec()),
        };
        let mut next = leaves;
        for (index, (path, column)) in layer.paths.iter().zip(layer.columns.iter()).enumerate() {
            let valued = match layer.present.is_some() || base.is_none() {
                true => column.valued(count),
                false => Vec::new(),
            };
            let kept = match (&presence, path.rsplit_once('.')) {
                (Some(_), Some((parent, _))) => {
                    let mut open = Bits::of(count, |row| {
                        layer.has(index, row) && !Bits::get(&valued, row)
                    });
                    if !Bits::none(&open) {
                        let objects = self.objects_at(parent);
                        open.iter_mut()
                            .zip(objects.iter())
                            .for_each(|(o, b)| *o &= !b);
                    }
                    open
                }
                _ => Vec::new(),
            };
            let removed = base.is_none()
                && layer.present.is_none()
                && Bits::none(&valued)
                && Bits::none(&kept);
            if removed {
                let keep: Vec<bool> = next
                    .iter()
                    .map(|(leaf, _)| !DotPath::within(leaf, path))
                    .collect();
                if let Some(tracked) = presence.as_mut() {
                    let mut flags = keep.iter();
                    tracked.retain(|_| flags.next().copied().unwrap_or(true));
                }
                let mut flags = keep.iter();
                next.retain(|_| flags.next().copied().unwrap_or(true));
                continue;
            }
            let fresh =
                base.is_none() && !next.iter().any(|(leaf, _)| DotPath::overlaps(leaf, path));
            let objects = column.objects();
            let needs = !fresh && (layer.present.is_some() || objects);
            let exact = match (needs, objects) {
                (true, false) => match Self::read(self.leaves(), path) {
                    Read::Leaf(at) => self.leaves().get(at).map(|(_, leaf)| leaf),
                    _ => None,
                },
                _ => None,
            };
            let has = |row: usize| layer.has(index, row);
            let (resolved, valued): (Leaf<'a>, Vec<u64>) = match (needs, exact) {
                (false, _) => (column.clone(), valued),
                (true, Some(old)) => {
                    let mut builder = ColumnBuilder::with_capacity(count);
                    let (fresh, before) = (column.column(), old.column());
                    for row in 0..count {
                        match has(row) {
                            true => builder.push_cell(&fresh, row),
                            false => builder.push_cell(&before, row),
                        }
                    }
                    let leaf = Leaf::typed(builder.finish());
                    let valued = match layer.present.is_some() {
                        true => leaf.valued(count),
                        false => Vec::new(),
                    };
                    (leaf, valued)
                }
                (true, None) => {
                    let leaf = Leaf::Any(
                        (0..count)
                            .map(|row| match (has(row), column.shared(row)) {
                                (false, _) => self.resolve(path, row),
                                (true, value @ Variable::Object(_)) => {
                                    match self.resolve(path, row) {
                                        existing @ Variable::Object(_) => {
                                            existing.merge_nested(&value)
                                        }
                                        _ => value,
                                    }
                                }
                                (true, value) => value,
                            })
                            .collect(),
                    );
                    let valued = match layer.present.is_some() {
                        true => leaf.valued(count),
                        false => Vec::new(),
                    };
                    (leaf, valued)
                }
            };
            let existing = next.iter().position(|(leaf, _)| leaf == path);
            if let Some(tracked) = presence.as_mut() {
                let kept_at = |at: usize| kept.get(at).copied().unwrap_or(0);
                let present = match &layer.present {
                    None if Bits::none(&kept) => Presence::Valued,
                    None => {
                        let mut bits = resolved.valued(count);
                        Bits::or(&mut bits, &kept);
                        Presence::Mask(Mask::Bits(bits.into()))
                    }
                    Some(masks) => {
                        let has = masks[index].dense(count);
                        let before = existing.map(|i| tracked[i].mask(&next[i].1, count));
                        Presence::Mask(Mask::Bits(match before {
                            Some(before) => has
                                .iter()
                                .zip(valued.iter())
                                .zip(before.iter())
                                .enumerate()
                                .map(|(at, ((h, v), b))| (h & (v | kept_at(at))) | (!h & b))
                                .collect(),
                            None => has
                                .iter()
                                .zip(valued.iter())
                                .enumerate()
                                .map(|(at, (h, v))| h & (v | kept_at(at)))
                                .collect(),
                        }))
                    }
                };
                match existing {
                    Some(i) => tracked[i] = present,
                    None => tracked.push(present),
                }
            }
            match existing {
                Some(i) => next[i].1 = resolved,
                None => next.push((path.clone(), resolved)),
            }
        }
        let mut all = layers;
        all.push(layer);
        Data::with_shape(
            rows.clone(),
            Shape::Patched {
                base,
                layers: all.into(),
                leaves: next.into(),
                nulls: None,
                presence: presence.map(Rc::from),
            },
        )
    }

    fn objects_at(&self, path: &str) -> Vec<u64> {
        let count = self.len();
        if let Shape::Patched {
            base: None,
            leaves,
            presence,
            ..
        } = &self.shape
        {
            match Self::read(leaves, path) {
                Read::Base => return vec![0; count.div_ceil(64)],
                Read::Leaf(index) => {
                    let leaf = &leaves[index].1;
                    return Bits::of(count, |row| {
                        presence
                            .as_ref()
                            .is_none_or(|presence| presence[index].at(leaf, row))
                            && matches!(leaf.shared(row), Variable::Object(_))
                    });
                }
                Read::Whole => {}
            }
        }
        let column = self.subtree(path);
        Bits::of(count, |row| matches!(column[row], Variable::Object(_)))
    }

    pub fn presence_bits(&self, index: usize) -> Option<Vec<u64>> {
        let Shape::Patched {
            presence: Some(presence),
            leaves,
            nulls,
            ..
        } = &self.shape
        else {
            return None;
        };
        let rows = self.len();
        let mut bits = presence
            .get(index)?
            .mask(&leaves.get(index)?.1, rows)
            .to_vec();
        if let Some(nulls) = nulls {
            bits.iter_mut()
                .zip(nulls.iter())
                .for_each(|(b, n)| *b &= !n);
        }
        Some(bits)
    }

    pub fn present(&self, path: &str) -> (Leaf<'a>, Vec<u64>) {
        let rows = self.len();
        if let (Binding::Column(index), Shape::Patched { leaves, nulls, .. }) =
            (self.binding(path).0, &self.shape)
        {
            let bits = self.presence_bits(index).unwrap_or_else(|| {
                let mut bits = Bits::ones(rows).to_vec();
                if let Some(nulls) = nulls {
                    bits.iter_mut()
                        .zip(nulls.iter())
                        .for_each(|(b, n)| *b &= !n);
                }
                bits
            });
            return (leaves[index].1.clone(), bits);
        }
        let mut bits = vec![0u64; rows.div_ceil(64)];
        let values: Col = (0..rows)
            .map(|row| match Self::lookup(&self.materialize_row(row), path) {
                Some(value) => {
                    Bits::set(&mut bits, row, true);
                    value
                }
                None => Variable::Null,
            })
            .collect();
        (Leaf::Any(values), bits)
    }

    pub fn leaves(&self) -> &[(Arc<str>, Leaf<'a>)] {
        match &self.shape {
            Shape::Plain(_) => &[],
            Shape::Patched { leaves, .. } => leaves,
        }
    }

    pub fn binding(&self, path: &str) -> (Binding, bool) {
        if path == "$" || path.starts_with("$.") || path.starts_with("$nodes") {
            return (Binding::Row, false);
        }
        match &self.shape {
            Shape::Plain(_) => (Binding::Row, false),
            Shape::Patched { base, leaves, .. } => match Self::read(leaves, path) {
                Read::Leaf(index) => (Binding::Column(index), false),
                Read::Base => match base {
                    None => (Binding::Absent, false),
                    Some(_) => (Binding::Row, false),
                },
                Read::Whole => (Binding::Row, true),
            },
        }
    }

    pub fn base(&self) -> Col {
        match &self.shape {
            Shape::Plain(values) => values.clone(),
            Shape::Patched {
                base: Some(base), ..
            } => base.clone(),
            Shape::Patched { base: None, .. } => {
                let shared = Variable::empty_object();
                (0..self.len()).map(|_| shared.clone()).collect()
            }
        }
    }
}

struct EditNode {
    pointer: String,
    exact: Option<usize>,
    under: Vec<usize>,
    others: Vec<usize>,
    own: Vec<usize>,
    children: Vec<EditNode>,
}

impl EditNode {
    fn holds(&self, leaf: usize) -> bool {
        self.exact == Some(leaf) || self.under.contains(&leaf) && !self.others.contains(&leaf)
    }

    fn of(
        path: &str,
        pointer: String,
        nested: Option<&Nested>,
        earlier: &[(Arc<str>, Leaf<'_>)],
        escape: fn(&str, &mut String),
    ) -> Option<EditNode> {
        let exact = earlier.iter().position(|(at, _)| &**at == path);
        let under: Vec<usize> = earlier
            .iter()
            .enumerate()
            .filter(|(_, (at, _))| DotPath::under(at, path))
            .map(|(index, _)| index)
            .collect();
        if exact.is_some() && !under.is_empty() {
            return None;
        }
        let mut own = Vec::new();
        let mut children = Vec::new();
        for node in nested.map_or(&[][..], |nested| &nested.nodes[..]) {
            let key = node.key().as_str();
            let mut at = pointer.clone();
            escape(key, &mut at);
            let inner = format!("{path}.{key}");
            let child = match node {
                Nest::Leaf(_, index) => match EditNode::of(&inner, at, None, earlier, escape)? {
                    leaf if leaf.under.is_empty() => EditNode {
                        own: vec![*index],
                        ..leaf
                    },
                    _ => return None,
                },
                Nest::Branch(_, nested) => EditNode::of(&inner, at, Some(nested), earlier, escape)?,
            };
            own.extend_from_slice(&child.own);
            children.push(child);
        }
        let others = under
            .iter()
            .copied()
            .filter(|&leaf| !children.iter().any(|child| child.holds(leaf)))
            .collect();
        Some(EditNode {
            pointer,
            exact,
            under,
            others,
            own,
            children,
        })
    }
}

enum EditKind<'a> {
    Dynamic,
    Flat {
        column: Leaf<'a>,
        before: Option<usize>,
    },
    Tree {
        branch: usize,
        root: EditNode,
    },
}

pub(crate) trait EditSink {
    fn diff_at(&mut self, pointer: &str, before: Option<&Variable>, after: Option<&Variable>);
    fn mark(&self) -> (usize, usize);
    fn reset(&mut self, mark: (usize, usize));
}

struct EditGroup<'a> {
    top: Arc<str>,
    pointer: String,
    layer: Vec<usize>,
    kind: EditKind<'a>,
}

pub(crate) struct Edits<'a> {
    groups: Vec<EditGroup<'a>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Cell {
    Absent,
    Container,
    Null,
    Bool(bool),
    Number(i128, u32),
    Text(Symbol),
}

impl Cell {
    pub fn of(value: &Variable) -> Option<Cell> {
        match value {
            Variable::Null => Some(Cell::Null),
            Variable::Bool(b) => Some(Cell::Bool(*b)),
            Variable::Number(d) => Some(Cell::Number(d.mantissa(), d.scale())),
            Variable::String(s) => Some(Cell::Text(s.clone())),
            Variable::Array(_) | Variable::Object(_) => Some(Cell::Container),
            Variable::Dynamic(_) => None,
        }
    }

    fn scalar(value: &Variable) -> Option<Cell> {
        Self::of(value).filter(|cell| *cell != Cell::Container)
    }

    fn earlier(value: Option<&Variable>) -> Option<Cell> {
        match value {
            Some(value) => Self::of(value),
            None => Some(Cell::Absent),
        }
    }
}

#[derive(Default)]
pub(crate) struct Keys {
    pub words: Vec<u64>,
    cells: FastCells,
}

type FastCells =
    std::collections::HashMap<Cell, u32, std::hash::BuildHasherDefault<ahash::AHasher>>;

impl Keys {
    pub fn mark(&mut self, tag: u64) {
        self.words.push(tag);
    }

    fn cell(&mut self, cell: Cell) -> Option<()> {
        let next = self.cells.len() as u32;
        if next > 1 << 16 && !self.cells.contains_key(&cell) {
            return None;
        }
        let id = *self.cells.entry(cell).or_insert(next);
        self.words.extend_from_slice(&[4, id as u64]);
        Some(())
    }

    fn scalar(&mut self, leaf: &Leaf, row: usize, blind: bool) -> Option<bool> {
        if blind && leaf.literal(row).is_some_and(|(_, _, container)| container) {
            return None;
        }
        if leaf.words(row, &mut self.words) {
            return Some(true);
        }
        if leaf.listed(row).is_some() {
            return None;
        }
        let cell = Cell::scalar(&leaf.get(row))?;
        let valued = cell != Cell::Null;
        self.cell(cell)?;
        Some(valued)
    }

    fn known(&mut self, leaf: &Leaf, row: usize) -> Option<bool> {
        if leaf.words(row, &mut self.words) {
            return Some(false);
        }
        if let Some((records, at)) = leaf.listed(row) {
            return match records.range(at) {
                Some(_) => self.cell(Cell::Container).map(|_| true),
                None => None,
            };
        }
        match leaf.get(row) {
            Variable::Null => None,
            value => self.blind(Cell::of(&value)?),
        }
    }

    fn earlier(&mut self, value: Option<&Variable>) -> Option<bool> {
        self.blind(Cell::earlier(value)?)
    }

    fn blind(&mut self, cell: Cell) -> Option<bool> {
        let container = cell == Cell::Container;
        self.cell(cell)?;
        Some(container)
    }
}

enum Before {
    Absent,
    Real(Variable),
    Virtual(Option<Variable>),
}

impl Before {
    fn of(node: &EditNode, base: Option<Variable>, prior: &Prior<'_, '_>) -> Option<Before> {
        match (node.exact, node.under.is_empty()) {
            (Some(leaf), _) => prior.known(leaf).map(Before::Real),
            (None, false) => match prior.touched(&node.under)? {
                true => Some(Before::Virtual(base)),
                false => Some(base.map_or(Before::Absent, Before::Real)),
            },
            (None, true) => Some(base.map_or(Before::Absent, Before::Real)),
        }
    }

    fn child(&self, key: &Symbol) -> Option<Variable> {
        match self {
            Before::Real(Variable::Object(map)) | Before::Virtual(Some(Variable::Object(map))) => {
                map.borrow().get(key).cloned()
            }
            _ => None,
        }
    }
}

impl<'a> Data<'a> {
    fn based(&self, row: usize) -> Option<&Variable> {
        match &self.shape {
            Shape::Plain(values) => values.get(row),
            Shape::Patched { base, .. } => base.as_ref().and_then(|base| base.get(row)),
        }
    }

    // A patch can delete the last leaf of an object without deleting the
    // object. The leaf index alone then cannot distinguish {} from a missing
    // parent. Only the affected key needs to be read from the layer history.
    fn may_hide_empty_object(&self, top: &str) -> bool {
        let Shape::Patched { base, layers, .. } = &self.shape else {
            return false;
        };
        // Without a base the first layer describes the original record.
        let patches = layers.iter().skip(usize::from(base.is_none()));
        patches.filter(|layer| !layer.flat).any(|layer| {
            layer.under(top).iter().any(|&index| {
                layer.segments[index].len() > 1
                    && (0..self.len())
                        .any(|row| layer.has(index, row) && layer.columns[index].null(row))
            })
        })
    }

    pub fn edits(
        &self,
        input: &Data<'a>,
        keys: &[Arc<str>],
        escape: fn(&str, &mut String),
    ) -> Option<Edits<'a>> {
        let layer = self.extends(input)?;
        if matches!(&input.shape, Shape::Patched { nulls: Some(_), .. }) {
            return None;
        }
        let earlier = input.leaves();
        let groups = keys
            .iter()
            .map(|top| {
                let own = layer.under(top).into_owned();
                let mut pointer = String::new();
                escape(top, &mut pointer);
                let exact = earlier.iter().position(|(path, _)| path == top);
                let under: Vec<usize> = earlier
                    .iter()
                    .enumerate()
                    .filter(|(_, (path, _))| DotPath::under(path, top))
                    .map(|(index, _)| index)
                    .collect();
                let parts = |index: usize| {
                    layer.paths[index]
                        .split('.')
                        .collect::<SmallVec<[&str; 4]>>()
                };
                let reserved = own
                    .iter()
                    .any(|&index| parts(index).iter().any(|part| *part == "$nodes"));
                let repeated = own.iter().enumerate().any(|(at, &index)| {
                    own[..at]
                        .iter()
                        .any(|&other| layer.paths[other] == layer.paths[index])
                });
                let deeper = own.iter().any(|&index| {
                    earlier
                        .iter()
                        .any(|(path, _)| DotPath::under(path, &layer.paths[index]))
                });
                let kind = match own.as_slice() {
                    _ if reserved || repeated || deeper || input.may_hide_empty_object(top) => {
                        EditKind::Dynamic
                    }
                    [] => EditKind::Dynamic,
                    [index] if layer.paths[*index] == *top => match under.is_empty() {
                        true => EditKind::Flat {
                            column: layer.columns[*index].clone(),
                            before: exact,
                        },
                        false => EditKind::Dynamic,
                    },
                    _ => layer
                        .nest()
                        .and_then(|nest| {
                            let branch = nest.nodes.iter().position(|node| {
                                matches!(node, Nest::Branch(key, _) if key.as_str() == &**top)
                            })?;
                            let Nest::Branch(_, nested) = &nest.nodes[branch] else {
                                return None;
                            };
                            let root =
                                EditNode::of(top, pointer.clone(), Some(nested), earlier, escape)?;
                            Some(EditKind::Tree { branch, root })
                        })
                        .unwrap_or(EditKind::Dynamic),
                };
                EditGroup {
                    top: top.clone(),
                    pointer,
                    layer: own,
                    kind,
                }
            })
            .collect();
        Some(Edits { groups })
    }

    fn single_layer(&self) -> Option<&Layer<'a>> {
        match &self.shape {
            Shape::Patched {
                base: None,
                layers,
                nulls: None,
                ..
            } => match &**layers {
                [layer] => Some(layer),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn whole_columns(&self) -> Option<Vec<(Vec<u32>, u32)>> {
        let layer = self.single_layer()?;
        let count = self.len();
        let mut columns = Vec::with_capacity(layer.columns.len() * 2);
        for (index, leaf) in layer.columns.iter().enumerate() {
            if layer.present.is_some() {
                columns.push((
                    (0..count)
                        .map(|row| u32::from(layer.has(index, row)))
                        .collect(),
                    2,
                ));
            }
            columns.push(leaf.codes(count));
        }
        Some(columns)
    }

    pub fn whole_exact(&self, row: usize) -> bool {
        let Some(layer) = self.single_layer() else {
            return false;
        };
        layer
            .columns
            .iter()
            .enumerate()
            .filter(|(index, _)| layer.has(*index, row))
            .all(|(_, leaf)| {
                if leaf.listed(row).is_some() {
                    return false;
                }
                match leaf.get(row) {
                    Variable::Dynamic(_) => false,
                    Variable::Array(_) | Variable::Object(_) => {
                        leaf.literal(row).is_some_and(|(_, _, container)| container)
                    }
                    _ => true,
                }
            })
    }

    pub fn key_columns(&self, input: &Data<'a>, edits: &Edits<'a>) -> Option<Vec<(Vec<u32>, u32)>> {
        let layer = self.extends(input)?;
        if !matches!(&input.shape, Shape::Patched { base: None, .. }) {
            return None;
        }
        let count = self.len();
        let earlier = input.leaves();
        let mut leaves: Vec<&Leaf<'a>> = Vec::new();
        let mut columns: Vec<(Vec<u32>, u32)> = Vec::new();
        for group in &edits.groups {
            for &index in &group.layer {
                leaves.push(&layer.columns[index]);
                if layer.present.is_some() {
                    columns.push((
                        (0..count)
                            .map(|row| u32::from(layer.has(index, row)))
                            .collect(),
                        2,
                    ));
                }
            }
            match &group.kind {
                EditKind::Dynamic => return None,
                EditKind::Flat { before, .. } => {
                    leaves.extend(before.iter().map(|&leaf| &earlier[leaf].1));
                }
                EditKind::Tree { root, .. } => {
                    leaves.extend(root.exact.iter().map(|&leaf| &earlier[leaf].1));
                    leaves.extend(
                        root.under
                            .iter()
                            .filter(|leaf| !root.others.contains(leaf))
                            .map(|&leaf| &earlier[leaf].1),
                    );
                    for &leaf in &root.under {
                        columns.push((input.leaf_states(leaf, count), 3));
                    }
                }
            }
        }
        columns.extend(leaves.into_iter().map(|leaf| leaf.codes(count)));
        Some(columns)
    }

    pub fn lists(&self, row: usize, id: usize, at: usize) -> Option<SmallVec<[&str; 2]>> {
        let Shape::Patched {
            base: None,
            leaves,
            presence,
            ..
        } = &self.shape
        else {
            return None;
        };
        Some(
            leaves
                .iter()
                .enumerate()
                .filter(|(_, (path, _))| !path.contains('.'))
                .filter(|(index, (_, leaf))| {
                    leaf.listed(row)
                        .is_some_and(|(records, found)| records.id() == id && found == at)
                        && presence
                            .as_ref()
                            .is_none_or(|presence| presence[*index].at(leaf, row))
                })
                .map(|(_, (path, _))| &**path)
                .collect(),
        )
    }

    pub fn edit_key(
        &self,
        input: &Data<'a>,
        edits: &Edits<'a>,
        row: usize,
        key: &mut Keys,
    ) -> bool {
        self.edit_cells(input, edits, row, key).is_some()
    }

    fn edit_cells(
        &self,
        input: &Data<'a>,
        edits: &Edits<'a>,
        row: usize,
        key: &mut Keys,
    ) -> Option<()> {
        let layer = self.extends(input)?;
        if !self.object(row) || !input.object(row) {
            return None;
        }
        let earlier = input.leaves();
        for group in &edits.groups {
            if !group.layer.iter().any(|&index| layer.has(index, row)) {
                key.mark(5);
                continue;
            }
            let based = || {
                input
                    .based(row)
                    .and_then(|base| Self::lookup(base, &group.top))
            };
            match &group.kind {
                EditKind::Dynamic => return None,
                EditKind::Flat { column, before, .. } => {
                    let blind = match before {
                        Some(leaf) => key.known(&earlier[*leaf].1, row)?,
                        None => key.earlier(based().as_ref())?,
                    };
                    key.scalar(column, row, blind)?;
                }
                EditKind::Tree { branch, root } => {
                    let Some(Nest::Branch(_, nested)) =
                        layer.nest().map(|nest| &nest.nodes[*branch])
                    else {
                        return None;
                    };
                    let prior = Prior {
                        input,
                        earlier,
                        row,
                    };
                    match Self::before_cells(root, based(), &prior, key)? {
                        before @ (Before::Real(Variable::Object(_)) | Before::Virtual(_)) => {
                            key.mark(8);
                            if matches!(before, Before::Virtual(_)) {
                                for &leaf in &root.under {
                                    match input.leaf_state(leaf, row) {
                                        3 => return None,
                                        state => key.mark(u64::from(state)),
                                    }
                                }
                            }
                            Self::tree_cells(layer, root, nested, &before, &prior, key)?;
                        }
                        _ => {
                            key.mark(9);
                            for &index in &group.layer {
                                match layer.has(index, row) {
                                    true => {
                                        key.scalar(&layer.columns[index], row, false)?;
                                    }
                                    false => key.mark(5),
                                }
                            }
                        }
                    }
                }
            }
        }
        Some(())
    }

    pub fn edit(
        &self,
        input: &Data<'a>,
        edits: &Edits<'a>,
        row: usize,
        sink: &mut dyn EditSink,
        list: &mut dyn FnMut(&str, &Leaf<'a>, usize) -> bool,
        unsettled: &mut dyn FnMut(&Arc<str>),
    ) -> Option<bool> {
        let layer = self.extends(input)?;
        if !self.object(row) || !input.object(row) {
            return None;
        }
        let prior = Prior {
            input,
            earlier: input.leaves(),
            row,
        };
        let mut varied = false;
        for group in &edits.groups {
            if !group.layer.iter().any(|&index| layer.has(index, row)) {
                continue;
            }
            let based = || {
                input
                    .based(row)
                    .and_then(|base| Self::lookup(base, &group.top))
            };
            let settled = match &group.kind {
                EditKind::Dynamic => false,
                EditKind::Flat { column, before } => {
                    let was = match before {
                        Some(leaf) => prior.known(*leaf).map(Before::Real),
                        None => Some(based().map_or(Before::Absent, Before::Real)),
                    };
                    if matches!(was, Some(Before::Absent))
                        && column
                            .listed(row)
                            .is_some_and(|(records, at)| records.range(at).is_some())
                        && list(&group.pointer, column, row)
                    {
                        continue;
                    }
                    let now = column.shared(row);
                    match (&was, &now) {
                        (None | Some(Before::Virtual(_)), _) => false,
                        (Some(Before::Real(Variable::Object(_))), Variable::Object(_)) => false,
                        (Some(Before::Real(was)), Variable::Null) => {
                            sink.diff_at(&group.pointer, Some(was), None);
                            true
                        }
                        (Some(Before::Real(was)), now) => {
                            sink.diff_at(&group.pointer, Some(was), Some(now));
                            true
                        }
                        (_, Variable::Null) => true,
                        (_, now) => {
                            sink.diff_at(&group.pointer, None, Some(now));
                            true
                        }
                    }
                }
                EditKind::Tree { branch, root } => {
                    let Some(Nest::Branch(_, nested)) =
                        layer.nest().map(|nest| &nest.nodes[*branch])
                    else {
                        return None;
                    };
                    let mark = sink.mark();
                    match Before::of(root, based(), &prior) {
                        None => false,
                        Some(before @ Before::Virtual(_)) => {
                            let walked = Self::walk(layer, root, nested, &before, &prior, sink);
                            if walked.is_none() {
                                sink.reset(mark);
                                unsettled(&group.top);
                                continue;
                            }
                            true
                        }
                        Some(Before::Real(was @ Variable::Object(_))) => {
                            match layer.patched(&was, nested, row) {
                                Some(after) => {
                                    sink.diff_at(&group.pointer, Some(&was), Some(&after));
                                    true
                                }
                                None => false,
                            }
                        }
                        Some(before) => {
                            let whole = layer.object_key(row, &group.top, &group.layer);
                            let was = match &before {
                                Before::Real(was) => Some(was),
                                _ => None,
                            };
                            sink.diff_at(&group.pointer, was, whole.as_ref());
                            true
                        }
                    }
                }
            };
            if !settled {
                varied = true;
                unsettled(&group.top);
            }
        }
        Some(varied)
    }

    fn walk(
        layer: &Layer<'a>,
        node: &EditNode,
        nested: &Nested,
        before: &Before,
        prior: &Prior<'_, 'a>,
        sink: &mut dyn EditSink,
    ) -> Option<()> {
        let row = prior.row;
        let start = sink.mark();
        for (child, nest) in node.children.iter().zip(&nested.nodes) {
            if !child.own.iter().any(|&index| layer.has(index, row)) {
                continue;
            }
            let inner = Before::of(child, before.child(nest.key()), prior)?;
            match (nest, inner) {
                (Nest::Leaf(_, index), inner) => {
                    let now = layer.columns[*index].shared(row);
                    match (inner, &now) {
                        (_, Variable::Null) | (Before::Virtual(_), _) => return None,
                        (Before::Real(Variable::Object(_)), Variable::Object(_)) => return None,
                        (Before::Real(was), _) => {
                            sink.diff_at(&child.pointer, Some(&was), Some(&now))
                        }
                        (Before::Absent, _) => sink.diff_at(&child.pointer, None, Some(&now)),
                    }
                }
                (Nest::Branch(_, nested), inner @ Before::Virtual(_)) => {
                    Self::walk(layer, child, nested, &inner, prior, sink)?
                }
                (Nest::Branch(_, nested), Before::Real(was @ Variable::Object(_))) => {
                    let after = layer.patched(&was, nested, row)?;
                    sink.diff_at(&child.pointer, Some(&was), Some(&after));
                }
                (Nest::Branch(_, nested), inner) => {
                    let fresh = layer.fresh(nested, row)?;
                    let was = match &inner {
                        Before::Real(was) => Some(was),
                        _ => None,
                    };
                    sink.diff_at(&child.pointer, was, Some(&fresh));
                }
            }
        }
        let (sets, deletes) = sink.mark();
        let kept = node
            .others
            .iter()
            .any(|&leaf| prior.input.leaf_state(leaf, row) == 2);
        match sets + deletes > start.0 + start.1 + 1 && !kept {
            true => None,
            false => Some(()),
        }
    }

    fn before_cells(
        node: &EditNode,
        base: Option<Variable>,
        prior: &Prior<'_, 'a>,
        key: &mut Keys,
    ) -> Option<Before> {
        match (node.exact, node.under.is_empty()) {
            (Some(leaf), _) => {
                key.known(&prior.earlier[leaf].1, prior.row)?;
                match prior.known(leaf)? {
                    Variable::Object(_) => None,
                    value => Some(Before::Real(value)),
                }
            }
            (None, false) if prior.touched(&node.under)? => {
                key.mark(7);
                Some(Before::Virtual(base))
            }
            (None, _) => {
                key.earlier(base.as_ref())?;
                Some(base.map_or(Before::Absent, Before::Real))
            }
        }
    }

    fn tree_cells(
        layer: &Layer<'a>,
        node: &EditNode,
        nested: &Nested,
        before: &Before,
        prior: &Prior<'_, 'a>,
        key: &mut Keys,
    ) -> Option<()> {
        let row = prior.row;
        let map = match before {
            Before::Real(Variable::Object(map)) | Before::Virtual(Some(Variable::Object(map))) => {
                Some(map.borrow())
            }
            _ => None,
        };
        let mut matched = 0;
        for (child, nest) in node.children.iter().zip(&nested.nodes) {
            if !child.own.iter().any(|&index| layer.has(index, row)) {
                key.mark(5);
                continue;
            }
            matched += usize::from(map.as_ref().is_some_and(|map| map.contains_key(nest.key())));
            let inner = match before {
                Before::Virtual(_) => {
                    Self::before_cells(child, before.child(nest.key()), prior, key)?
                }
                _ => {
                    let value = before.child(nest.key());
                    key.earlier(value.as_ref())?;
                    value.map_or(Before::Absent, Before::Real)
                }
            };
            match (nest, &inner) {
                (Nest::Leaf(..), Before::Virtual(_)) => return None,
                (Nest::Leaf(_, index), inner) => {
                    let blind = matches!(
                        inner,
                        Before::Real(Variable::Array(_) | Variable::Object(_))
                    );
                    if !key.scalar(&layer.columns[*index], row, blind)? {
                        return None;
                    }
                }
                (
                    Nest::Branch(_, nested),
                    Before::Virtual(_) | Before::Real(Variable::Object(_)),
                ) => {
                    key.mark(8);
                    Self::tree_cells(layer, child, nested, &inner, prior, key)?;
                }
                (Nest::Branch(..), _) => {
                    key.mark(9);
                    for &index in &child.own {
                        match layer.has(index, row) {
                            true if key.scalar(&layer.columns[index], row, false)? => {}
                            true => return None,
                            false => key.mark(5),
                        }
                    }
                }
            }
        }
        if let Some(map) = map {
            key.mark(10 + u64::from(map.len() > matched));
        }
        Some(())
    }
}

struct Prior<'p, 'a> {
    input: &'p Data<'a>,
    earlier: &'p [(Arc<str>, Leaf<'a>)],
    row: usize,
}

impl Prior<'_, '_> {
    fn known(&self, index: usize) -> Option<Variable> {
        match self.earlier[index].1.shared(self.row) {
            Variable::Null => None,
            value => Some(value),
        }
    }

    fn touched(&self, under: &[usize]) -> Option<bool> {
        let mut unknown = false;
        for &index in under {
            match self.input.leaf_state(index, self.row) {
                0 => {}
                3 => unknown = true,
                _ => return Some(true),
            }
        }
        (!unknown).then_some(false)
    }
}
