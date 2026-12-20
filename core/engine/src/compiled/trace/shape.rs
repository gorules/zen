//! Link literal table paths once per trace template. The declaration is a
//! prediction only. Inherited fields and insertion slots can change the actual
//! names, their order and even whether compact publication is legal.
use super::core;
use super::rows::REFERENCE_FROM;
use super::value::{self, FastMap, Val};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Records};
use crate::compiled::runtime::{Data, Key, LayoutSite};
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use zen_types::decision::DecisionTableContent;
use zen_types::path::DotPath;

pub(super) struct TablePlan {
    pub open: String,
    pub close: String,
    declared: Option<Layout>,
    variants: Mutex<VecDeque<Layout>>,
}

// Keep the declared layout even when incoming records churn. A detached
// document holds its own Arc<Shape> and remains valid after eviction.
const VARIANTS: usize = 4;

impl TablePlan {
    pub fn link(
        content: &DecisionTableContent,
        list: bool,
        pass: bool,
        at: &[Key],
        physical: &str,
    ) -> Option<Self> {
        if pass && (!list || at.is_empty()) || list && at.iter().any(|s| s.starts_with('$')) {
            return None;
        }
        let mut open = String::new();
        let mut close = String::new();
        if pass {
            open.push_str("{\"$set\":{");
            value::write_str(&core::to_ptr(at), &mut open);
            open.push(':');
            close.push_str("}}");
        } else if list {
            for key in at {
                open.push('{');
                value::write_str(key, &mut open);
                open.push(':');
                close.push('}');
            }
        }
        let prefix = (!list && !physical.is_empty()).then_some(physical);
        let declared = eligible(content.outputs.len()).then(|| {
            Layout::new(
                content
                    .outputs
                    .iter()
                    .map(|field| {
                        let local = Data::field_path(field.write_path().0);
                        match prefix {
                            None => local,
                            Some(p) => joined(p, &local),
                        }
                    })
                    .collect(),
            )
        });
        Census::domain("trace table publication plans", 1, 0);
        Some(Self {
            open,
            close,
            declared,
            variants: Mutex::default(),
        })
    }

    pub fn bind<'a>(
        &self,
        prefix: Option<&str>,
        names: impl ExactSizeIterator<Item = &'a str> + Clone,
    ) -> Option<Arc<Shape>> {
        // At the reference threshold the entire object could be a $ref.
        // Width alone disproves admission. Never retain those keys.
        if !eligible(names.len()) {
            return None;
        }
        if let Some(layout) = &self.declared {
            if layout.matches(prefix, names.clone()) {
                return layout.reuse();
            }
        }
        let mut variants = self.variants.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = variants.iter().find(|v| v.matches(prefix, names.clone())) {
            return found.reuse();
        }
        let paths = names
            .map(|key| match prefix {
                None => Key::from(key),
                Some(p) => joined(p, key),
            })
            .collect();
        let layout = Layout::new(paths);
        let shape = layout.shape.clone();
        if variants.len() == VARIANTS {
            variants.pop_front();
            Census::domain("trace table shapes evicted", 1, 0);
        }
        variants.push_back(layout);
        shape
    }
}

fn eligible(width: usize) -> bool {
    (1..REFERENCE_FROM).contains(&width)
}

fn joined(prefix: &str, local: &str) -> Key {
    if local.is_empty() {
        Key::from(prefix)
    } else {
        Key::from(format!("{prefix}.{local}"))
    }
}

struct Layout {
    paths: Box<[Key]>,
    shape: Option<Arc<Shape>>,
}

impl Layout {
    fn new(paths: Box<[Key]>) -> Self {
        Census::domain("trace table shapes bound", 1, 0);
        let mut segments = 0;
        let shape = Shape::link(&paths, &mut segments).map(Arc::new);
        Census::domain("trace table path segments", segments, 0);
        if shape.is_none() {
            Census::domain("trace table shapes rejected", 1, 0);
        }
        Self { paths, shape }
    }

    fn matches<'a>(
        &self,
        prefix: Option<&str>,
        names: impl ExactSizeIterator<Item = &'a str>,
    ) -> bool {
        self.paths.len() == names.len()
            && self
                .paths
                .iter()
                .zip(names)
                .all(|(path, key)| match prefix {
                    None => path.as_ref() == key,
                    Some(p) if key.is_empty() => path.as_ref() == p,
                    Some(p) => DotPath::tail(path, p) == Some(key),
                })
    }

    fn reuse(&self) -> Option<Arc<Shape>> {
        Census::domain("trace table shapes reused", 1, 0);
        self.shape.clone()
    }
}

// A projected tuple has at most seven *distinct* fields. There can be
// many more insertion slots. Remember just the first live position of
// each field, independent of which physical slot supplied it.
#[derive(Clone, Copy, Default, Eq, Hash, PartialEq)]
pub(super) struct Order {
    fields: [u8; REFERENCE_FROM - 1],
    mask: u8,
}

impl Order {
    pub fn insert(&mut self, field: usize) {
        if !self.contains(field) {
            self.fields[self.mask.count_ones() as usize] = field as u8;
            self.mask |= 1 << field;
        }
    }

    pub fn contains(self, field: usize) -> bool {
        self.mask & (1 << field) != 0
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.fields[..self.mask.count_ones() as usize]
            .iter()
            .map(|&field| field as usize)
    }
}

pub(super) struct Shape {
    pub heads: Box<[Key]>,
    pub interleaved: bool,
    roots: Vec<Branch>,
    slots: LayoutSite<Option<Box<[u8]>>>,
    dense: Order,
    full: OnceLock<Pattern>,
    sparse: Mutex<FastMap<Order, Arc<Pattern>>>,
}

impl Shape {
    fn link(paths: &[Key], segments: &mut usize) -> Option<Self> {
        let fields: Fields<'_> = paths
            .iter()
            .enumerate()
            .map(|(i, k)| (i, k.as_ref()))
            .collect();
        let mut heads = vec![None; fields.len()];
        let roots = Branch::object(&fields, Some(&mut heads), segments)?;
        let mut dense = Order::default();
        for field in 0..fields.len() {
            dense.insert(field);
        }
        Some(Self {
            heads: heads.into_iter().collect::<Option<_>>()?,
            interleaved: roots.iter().any(Branch::interleaved),
            roots,
            slots: LayoutSite::default(),
            dense,
            full: OnceLock::new(),
            sparse: Mutex::default(),
        })
    }

    // Only Records can establish that repeated names are insertion ranks
    // for one payload. Cache that mapping on the immutable source, never
    // on the names alone. Selections and replacement payloads rebind it.
    pub fn orders(&self, records: &Records<'_>, start: usize, end: usize) -> Option<Vec<Order>> {
        let fields = records.fields();
        let slots = records.ordered_fields();
        if std::ptr::eq(fields, slots) || start == end {
            return Some(Vec::new());
        }
        let ranks = records.descriptor.item_hints(&self.slots, || {
            slots
                .iter()
                .map(|(name, value, _)| {
                    let field = records.descriptor.record_slot(fields, name.as_str())?;
                    value.same(&fields[field].1).then_some(field as u8)
                })
                .collect()
        });
        let mut orders = vec![Order::default(); end - start];
        for ((_, _, mask), &field) in slots.iter().zip(ranks.as_ref()?.iter()) {
            for base in (start..end).step_by(64) {
                let live = Bits::word(mask, base, end - base);
                Bits::each(live, base - start, |i| orders[i].insert(field as usize));
            }
        }
        Some(orders)
    }

    // The common dense tuple takes no lock or local allocation after its
    // first use. Other orders include sparse numeric deltas. Keep only live
    // orders, and take the lock once per distinct order per write.
    pub fn plan<'a>(
        &'a self,
        order: Order,
        local: &'a mut FastMap<Order, Arc<Pattern>>,
    ) -> &'a Pattern {
        if order == self.dense {
            return self.full.get_or_init(|| Pattern::new(&self.roots, order));
        }
        if let Some(full) = self.full.get().filter(|full| full.order == order) {
            return full;
        }
        local.entry(order).or_insert_with(|| {
            let mut sparse = self.sparse.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(plan) = sparse.get(&order) {
                return plan.clone();
            }
            let plan = Arc::new(Pattern::new(&self.roots, order));
            // Pricing and emission see the grouped tuple. Reuse its
            // pattern even when grouping moved an interleaved sibling.
            if plan.order != order {
                sparse.entry(plan.order).or_insert_with(|| plan.clone());
            }
            sparse.insert(order, plan.clone());
            plan
        })
    }
}

type Fields<'a> = SmallVec<[(usize, &'a str); REFERENCE_FROM]>;

// Each edge contains a whole unbranched run of escaped JSON keys. Only
// forks recurse, so call depth is bounded by the field count, even for a
// very deep single field. Keys and JS lengths are shared across all masks.
struct Branch {
    mask: usize,
    before: Arc<str>,
    after: Option<Arc<str>>,
    len: usize,
    children: Vec<Branch>,
}

impl Branch {
    // If each subtree occupies consecutive fields, removing absent fields
    // cannot change the relative order of the remaining ones.
    fn interleaved(&self) -> bool {
        let span = self.mask >> self.mask.trailing_zeros();
        !(span + 1).is_power_of_two() || self.children.iter().any(Self::interleaved)
    }

    fn object(
        fields: &Fields<'_>,
        mut heads: Option<&mut [Option<Key>]>,
        segments: &mut usize,
    ) -> Option<Vec<Self>> {
        let mut branches = Vec::new();
        let mut emitted = 0usize;
        for &(i, path) in fields {
            if emitted & (1 << i) != 0 {
                continue;
            }
            let first = path.split('.').next()?;
            let mut group: Fields<'_> = fields
                .iter()
                .copied()
                .filter(|(_, k)| k.split('.').next() == Some(first))
                .collect();
            let mask = group.iter().fold(0usize, |m, (i, _)| m | (1 << i));
            emitted |= mask;
            let mut before = String::new();
            let mut len = 0;
            let mut depth = 0;
            let children = loop {
                let segment = group[0].1.split('.').next()?;
                *segments += 1;
                let key = DotPath::unescape(segment);
                if key.starts_with('$')
                    || value::array_index(&key).is_some()
                    || DotPath::escape(&key) != segment
                {
                    return None;
                }
                if depth == 0 {
                    if let Some(heads) = heads.as_deref_mut() {
                        let head = Key::from(key.as_ref());
                        for &(slot, _) in &group {
                            heads[slot] = Some(head.clone());
                        }
                    }
                }
                value::write_str(&key, &mut before);
                before.push(':');
                len += value::js_str_quoted_len(&key) + 1;
                if group.len() == 1 && segment == group[0].1 {
                    break Vec::new();
                }
                // A terminal in a non-singleton group is a duplicate or
                // an ancestor of another write. Both need the exact writer.
                for (_, rest) in &mut group {
                    *rest = rest.split_once('.')?.1;
                }
                let next = group[0].1.split('.').next();
                if group.iter().any(|(_, k)| k.split('.').next() != next) {
                    break Self::object(&group, None, segments)?;
                }
                depth += 1;
                before.push('{');
                len += 2;
            };
            branches.push(Self {
                mask,
                before: before.into(),
                after: (depth > 0).then(|| Arc::from("}".repeat(depth))),
                len,
                children,
            });
        }
        Some(branches)
    }
}

enum Part {
    Byte(char),
    Text(Arc<str>),
    Cell(usize),
}

#[derive(Default)]
pub(super) struct Pattern {
    parts: Vec<Part>,
    order: Order,
    pub len: usize,
}

impl Pattern {
    fn new(roots: &[Branch], order: Order) -> Self {
        let mut plan = Self::default();
        plan.object(roots, order.mask as usize, order);
        Census::domain("trace table masks bound", 1, 0);
        plan
    }

    pub fn fields(&self) -> impl Iterator<Item = usize> + '_ {
        self.order.iter()
    }

    fn object(&mut self, branches: &[Branch], mut mask: usize, order: Order) {
        self.parts.push(Part::Byte('{'));
        self.len += 2;
        // First *present* slot sets insertion order. With [a.x, b, a.y]
        // a missing x puts b before a, even if a was declared first.
        for slot in order.iter() {
            if mask & (1 << slot) == 0 {
                continue;
            }
            let branch = branches.iter().find(|b| b.mask & (1 << slot) != 0).unwrap();
            self.parts.push(Part::Text(branch.before.clone()));
            self.len += branch.len;
            if branch.children.is_empty() {
                // Group the tuple itself in wire order. A numeric step
                // may omit the field that established a parent's rank.
                let rank = self.order.mask.count_ones() as usize;
                self.parts.push(Part::Cell(rank));
                self.order.insert(slot);
            } else {
                self.object(&branch.children, mask & branch.mask, order);
            }
            if let Some(after) = &branch.after {
                self.parts.push(Part::Text(after.clone()));
            }
            mask &= !branch.mask;
            if mask != 0 {
                self.parts.push(Part::Byte(','));
                self.len += 1;
            }
        }
        self.parts.push(Part::Byte('}'));
    }

    pub fn write(&self, v: &Val, out: &mut String) {
        for part in &self.parts {
            match part {
                Part::Byte(ch) => out.push(*ch),
                Part::Text(s) => out.push_str(s),
                Part::Cell(i) => {
                    let x = match v {
                        Val::Obj(o) => o.value_at(*i),
                        _ => v,
                    };
                    value::write_json(x, out);
                }
            }
        }
    }
}

pub(super) fn ordinal(i: usize) -> &'static str {
    // Step objects sort integer keys. Keep the order of projected fields.
    &"abcdefg"[i..i + 1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::inspect::{self, ColumnEvent};

    fn plan() -> TablePlan {
        TablePlan {
            open: String::new(),
            close: String::new(),
            declared: None,
            variants: Mutex::default(),
        }
    }

    #[test]
    fn matching_uses_the_published_paths_and_reuses_negative_proofs() {
        let plan = plan();
        let paths = ["x.a", "x.b"];
        let shape = plan.bind(Some("x"), ["a", "b"].into_iter()).unwrap();
        let flat = plan.bind(None, paths.into_iter()).unwrap();
        assert!(Arc::ptr_eq(&shape, &flat));
        let swapped = plan.bind(Some("x"), ["b", "a"].into_iter()).unwrap();
        assert!(!Arc::ptr_eq(&shape, &swapped));
        let other = plan.bind(Some("y"), ["a", "b"].into_iter()).unwrap();
        assert!(!Arc::ptr_eq(&shape, &other));
        let root = plan.bind(Some("x"), [""].into_iter()).unwrap();
        assert!(Arc::ptr_eq(
            &root,
            &plan.bind(None, ["x"].into_iter()).unwrap()
        ));

        for paths in [
            ["a", "a"],
            ["a", "a.x"],
            ["b.x", "b"],
            ["a.x", "a.x.y"],
            ["bad.", "b"],
            ["", "b"],
            ["a..b", "b"],
            [r"\plain", "b"],
            ["x.1", "b"],
            ["a.$ref", "b"],
            [r"a\b", "b"],
        ] {
            assert!(plan.bind(None, paths.into_iter()).is_none());
            inspect::record_columns();
            assert!(plan.bind(None, paths.into_iter()).is_none());
            assert_eq!(
                inspect::columns(),
                [ColumnEvent::Domain("trace table shapes reused", 1)]
            );
        }
        assert!(plan
            .bind(None, ["wide"; REFERENCE_FROM].into_iter())
            .is_none());
        assert_eq!(plan.variants.lock().unwrap().len(), VARIANTS);
        // Eviction cannot invalidate a captured row.
        let mut out = String::new();
        root.plan(root.dense, &mut FastMap::default())
            .write(&Val::Null, &mut out);
        assert_eq!(out, r#"{"x":null}"#);
    }

    #[test]
    fn repeated_order_slots_require_one_payload_and_use_the_first_live_slot() {
        use crate::compiled::leaf::{Field, Leaf};
        use std::rc::Rc;
        use zen_expression::Variable;

        let shape = plan().bind(None, ["a.x", "b", "a.y"].into_iter()).unwrap();
        let value = || Leaf::Any(Rc::from([Variable::Null, Variable::Null]));
        let fields: Vec<Field<'static>> = ["a.x", "b", "a.y"]
            .into_iter()
            .map(|name| (name.into(), value(), Rc::<[u64]>::from([3])))
            .collect();
        let records = |other: Leaf<'static>| {
            let mut early = fields[0].clone();
            early.2 = Rc::from([1]);
            let late = (early.0.clone(), other, Rc::<[u64]>::from([3]));
            Records::new(1, vec![0, 2], vec![1], fields.clone(), None).with_order(Some(vec![
                early,
                fields[1].clone(),
                late,
                fields[2].clone(),
            ]))
        };
        let good = records(fields[0].1.clone());
        let orders = shape.orders(&good, 0, 2).unwrap();
        let mut local = FastMap::default();
        for (order, expected) in orders.into_iter().zip([[0, 2, 1], [1, 0, 2]]) {
            let pattern = shape.plan(order, &mut local);
            assert!(pattern.fields().eq(expected));
        }
        // An equal-valued but independently stored column does not prove
        // the duplicate name is an order slot for the original field.
        assert!(shape.orders(&records(value()), 0, 2).is_none());
    }

    #[test]
    fn only_live_masks_are_linked_and_the_first_present_sibling_sets_the_order() {
        let shape = plan()
            .bind(None, ["a.deep.x", "b", "a.deep.y", r"\🎲\:.q"].into_iter())
            .unwrap();
        let cases = [
            (0, "{}"),
            (1, r#"{"a":{"deep":{"x":null}}}"#),
            (6, r#"{"b":1,"a":{"deep":{"y":2}}}"#),
            (15, r#"{"a":{"deep":{"x":null,"y":2}},"b":1,"🎲.":{"q":3}}"#),
        ];
        for _ in 0..2 {
            let mut local = FastMap::default();
            for (mask, expected) in cases {
                let mut order = Order::default();
                for i in 0..4 {
                    if mask & (1 << i) != 0 {
                        order.insert(i);
                    }
                }
                let plan = shape.plan(order, &mut local);
                let mut obj = value::Obj::default();
                for i in plan.fields() {
                    let v = if i == 0 {
                        Val::Null
                    } else {
                        Val::int(i as i64)
                    };
                    obj.push_unique(ordinal(i).into(), v);
                }
                let cells = obj.values().map(value::json_len).sum::<usize>();
                let mut text = String::new();
                plan.write(&Val::obj(obj), &mut text);
                assert_eq!(text, expected);
                assert_eq!(plan.len + cells, text.encode_utf16().count());
            }
        }
        assert!(shape.full.get().is_some());
        assert_eq!(shape.sparse.lock().unwrap().len(), 3);
    }
}
