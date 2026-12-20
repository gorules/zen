//! Link literal table paths once per trace template. The declaration is a
//! prediction only. Inherited fields and insertion slots can change the actual
//! names, their order and even whether compact publication is legal.
use super::core;
use super::native::Members;
use super::rows::REFERENCE_FROM;
use super::value::{self, FastMap, Val};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Records};
use crate::compiled::runtime::{Data, Key, LayoutSite, Reader};
use smallvec::SmallVec;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use zen_types::decision::DecisionTableContent;
use zen_types::path::DotPath;
use zen_types::variable::VariableMap;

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
        // Reference eligibility belongs to the actual publication and its
        // sources. Width alone says nothing about an available reference.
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
    width != 0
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

// Keyed by the first live insertion rank, independently of the physical
// slot supplying the value. Keep small orders inline, including the mask.
#[derive(Clone, Default, Eq, Hash, PartialEq)]
pub(super) struct Order {
    fields: SmallVec<[usize; 8]>,
    mask: SmallVec<[u64; 1]>,
    // Data::row_with grows a map from empty. Records reserve the source
    // directory, including slots which are absent on a particular item.
    growing: bool,
    spilled_root: bool,
}

impl Order {
    pub fn insert(&mut self, field: usize) {
        let word = field / 64;
        if word >= self.mask.len() {
            self.mask.resize(word + 1, 0);
        }
        let bit = 1 << (field % 64);
        if self.mask[word] & bit == 0 {
            self.mask[word] |= bit;
            self.fields.push(field);
        }
    }

    pub fn contains(&self, field: usize) -> bool {
        self.mask
            .get(field / 64)
            .is_some_and(|word| word & (1 << (field % 64)) != 0)
    }

    pub fn growing(&mut self) {
        self.growing = true;
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.fields.iter().copied()
    }
}

pub(super) struct Shape {
    pub heads: Box<[Key]>,
    pub interleaved: bool,
    pub paths: Box<[Key]>,
    segments: OnceLock<Box<[Box<[Key]>]>>,
    roots: Directory,
    slots: LayoutSite<Option<Box<[usize]>>>,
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
        let roots = Directory::link(&fields, Some(&mut heads), segments)?;
        let mut dense = Order::default();
        for field in 0..fields.len() {
            dense.insert(field);
        }
        Some(Self {
            heads: heads.into_iter().collect::<Option<_>>()?,
            paths: paths.into(),
            segments: OnceLock::new(),
            interleaved: roots.regroup,
            roots,
            slots: LayoutSite::default(),
            dense,
            full: OnceLock::new(),
            sparse: Mutex::default(),
        })
    }

    pub fn wide(&self) -> bool {
        self.roots.wide
    }

    pub fn candidate(&self, source: &VariableMap) -> bool {
        // Equality checks actual value counts before any membership.
        source.len() >= REFERENCE_FROM
            && Members::bind(source).is_none_or(|source| self.roots.candidate(&source))
    }

    pub fn segments(&self, field: usize) -> &[Key] {
        &self.segments.get_or_init(|| {
            self.paths
                .iter()
                .map(|path| {
                    path.split('.')
                        .map(|part| Key::from(DotPath::unescape(part).as_ref()))
                        .collect()
                })
                .collect()
        })[field]
    }

    pub fn policy(records: &Records<'_>) -> Option<Arc<Self>> {
        static SITE: OnceLock<LayoutSite<Option<Arc<Shape>>>> = OnceLock::new();
        let binding = records
            .descriptor
            .item_hints(SITE.get_or_init(Default::default), || {
                let fields = records.fields();
                if fields.is_empty() {
                    return None;
                }
                Layout::new(
                    fields
                        .iter()
                        .map(|(key, ..)| Key::from(key.as_str()))
                        .collect(),
                )
                .shape
            });
        (*binding).clone()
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
            let mut covered = Order::default();
            let mut ranks = Vec::with_capacity(slots.len());
            for (name, value, _) in slots {
                let field = records.descriptor.record_slot(fields, name.as_str())?;
                if !value.same(&fields[field].1) {
                    return None;
                }
                covered.insert(field);
                ranks.push(field);
            }
            // Even an always-missing physical slot can affect dictionary
            // reservation at a branch. Do not infer it from a partial view.
            (covered.fields.len() == fields.len()).then(|| ranks.into_boxed_slice())
        });
        let mut orders = vec![Order::default(); end - start];
        for ((_, _, mask), &field) in slots.iter().zip(ranks.as_ref()?.iter()) {
            for base in (start..end).step_by(64) {
                let live = Bits::word(mask, base, end - base);
                Bits::each(live, base - start, |i| orders[i].insert(field));
            }
        }
        if !self.roots.dictionary
            && slots.len() >= REFERENCE_FROM
            && fields.iter().all(|(key, ..)| DotPath::plain(key.as_str()))
            && dictionary(slots.len())
        {
            for order in &mut orders {
                order.spilled_root = true;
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
        local.entry(order.clone()).or_insert_with(|| {
            let mut sparse = self.sparse.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(plan) = sparse.get(&order) {
                return plan.clone();
            }
            let plan = Arc::new(Pattern::new(&self.roots, order.clone()));
            // Arbitrary sparse layouts may generate an unbounded number of
            // permutations. Detached writers retain their own local handles.
            if sparse.len() >= 256 {
                sparse.clear();
            }
            // Pricing and emission see the grouped tuple. Reuse its
            // pattern even when grouping moved an interleaved sibling.
            if plan.order != order && !order.growing && !order.spilled_root {
                sparse
                    .entry(plan.order.clone())
                    .or_insert_with(|| plan.clone());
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
struct Directory {
    branches: Vec<Branch>,
    slots: FastMap<usize, usize>,
    dictionary: bool,
    regroup: bool,
    wide: bool,
}

fn dictionary(capacity: usize) -> bool {
    Reader::dictionary(capacity)
}

struct Branch {
    name: Key,
    before: Arc<str>,
    after: Option<Arc<str>>,
    len: usize,
    children: Option<Directory>,
}

impl Directory {
    // Only a real branching object can be a wide reference. A wrapper
    // compressed into an edge always has just one immediate child.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn candidate(&self, source: &Members<'_>) -> bool {
        self.wide
            && (source.len() <= self.branches.len()
                && self.branches.iter().any(|b| source.contains(&b.name))
                || self.branches.iter().any(|b| {
                    b.children
                        .as_ref()
                        .is_some_and(|child| child.candidate(source))
                }))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn link(
        fields: &Fields<'_>,
        mut heads: Option<&mut [Option<Key>]>,
        segments: &mut usize,
    ) -> Option<Self> {
        let mut indices = FastMap::default();
        let mut groups = Vec::<Fields<'_>>::new();
        let mut slots = FastMap::default();
        let mut regroup = false;
        for &(slot, path) in fields {
            let key = path.split('.').next()?;
            let i = *indices.entry(key).or_insert_with(|| {
                groups.push(Fields::new());
                groups.len() - 1
            });
            regroup |= i + 1 != groups.len();
            slots.insert(slot, i);
            groups[i].push((slot, path));
        }
        let dictionary = dictionary(groups.len());
        let mut branches = Vec::with_capacity(groups.len());
        for mut group in groups {
            let name = Key::from(DotPath::unescape(group[0].1.split('.').next()?).as_ref());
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
                    break None;
                }
                // A terminal in a non-singleton group is a duplicate or
                // an ancestor of another write. Both need the exact writer.
                for (_, rest) in &mut group {
                    *rest = rest.split_once('.')?.1;
                }
                let next = group[0].1.split('.').next();
                if group.iter().any(|(_, k)| k.split('.').next() != next) {
                    let child = Self::link(&group, None, segments)?;
                    regroup |= child.regroup;
                    break Some(child);
                }
                depth += 1;
                before.push('{');
                len += 2;
            };
            branches.push(Branch {
                name,
                before: before.into(),
                after: (depth > 0).then(|| Arc::from("}".repeat(depth))),
                len,
                children,
            });
        }
        let wide = branches.len() >= REFERENCE_FROM
            || branches
                .iter()
                .any(|b| b.children.as_ref().is_some_and(|child| child.wide));
        Some(Self {
            branches,
            slots,
            dictionary,
            regroup: regroup || dictionary,
            wide,
        })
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
    fn new(roots: &Directory, order: Order) -> Self {
        let mut plan = Self::default();
        plan.object(roots, &order.fields, order.growing, order.spilled_root);
        Census::domain("trace table masks bound", 1, 0);
        plan
    }

    pub fn fields(&self) -> impl Iterator<Item = usize> + '_ {
        self.order.iter()
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn object(&mut self, dir: &Directory, fields: &[usize], growing: bool, spilled: bool) {
        self.parts.push(Part::Byte('{'));
        self.len += 2;
        // First *present* slot sets insertion order. With [a.x, b, a.y]
        // a missing x puts b before a, even if a was declared first.
        let mut live = SmallVec::<[usize; 8]>::new();
        let mut slots = SmallVec::<[SmallVec<[usize; 1]>; 8]>::new();
        slots.resize_with(dir.branches.len(), SmallVec::new);
        for slot in fields {
            let i = dir.slots[slot];
            if slots[i].is_empty() {
                live.push(i);
            }
            slots[i].push(*slot);
        }
        // Mirror native::each_entry. A sparse numeric delta already has
        // its base's ordering, including any dictionary sort.
        if spilled || dir.dictionary && (!growing || dictionary(live.len())) {
            live.sort_unstable_by(|&a, &b| dir.branches[a].name.cmp(&dir.branches[b].name));
        }
        for (pos, i) in live.into_iter().enumerate() {
            if pos != 0 {
                self.parts.push(Part::Byte(','));
                self.len += 1;
            }
            let branch = &dir.branches[i];
            self.parts.push(Part::Text(branch.before.clone()));
            self.len += branch.len;
            if let Some(children) = &branch.children {
                self.object(children, &slots[i], growing, false);
            } else {
                let rank = self.order.fields.len();
                self.parts.push(Part::Cell(rank));
                self.order.insert(slots[i][0]);
            }
            if let Some(after) = &branch.after {
                self.parts.push(Part::Text(after.clone()));
            }
        }
        self.parts.push(Part::Byte('}'));
    }

    pub fn write_cells(&self, out: &mut String, mut write: impl FnMut(usize, &mut String)) {
        for part in &self.parts {
            match part {
                Part::Byte(ch) => out.push(*ch),
                Part::Text(s) => out.push_str(s),
                Part::Cell(i) => write(self.order.fields[*i], out),
            }
        }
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

// The packer's numeric step sorts array-index keys. A nonnumeric prefix
// keeps arbitrary-width ordinal keys in tuple order.
pub(super) fn ordinal(i: usize) -> std::rc::Rc<str> {
    std::rc::Rc::from(format!("k{i}"))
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
    fn public_wide_membership_uses_slots_for_reordered_hits_and_disjoint_misses() {
        use crate::compiled::trace::native::{deep_merge, merges_to, veq};
        use zen_types::symbol::Symbol;
        use zen_types::variable::{Shape as ObjectShape, Variable};

        const WIDTH: usize = 1024;
        // Every name has the same short shape fingerprint, including all
        // misses. A linear lookup has to compare every candidate in full.
        let names: Vec<_> = (0..2 * WIDTH)
            .map(|i| Symbol::from(format!("membership_{i:04}")))
            .collect();
        let forward = ObjectShape::of(&names[..WIDTH]);
        let reverse = ObjectShape::of(names[..WIDTH].iter().rev());
        let values = (0..WIDTH).map(|i| Variable::from(serde_json::json!(i)));
        let left = Variable::from_object(VariableMap::from_shape(forward.clone(), values.clone()));
        let right = Variable::from_object(VariableMap::from_shape(reverse.clone(), values.rev()));
        let disjoint = plan()
            .bind(None, names[WIDTH..].iter().map(|key| key.as_str()))
            .unwrap();
        let source = right.as_object().unwrap();
        let count = |work: &[ColumnEvent], name: &str| -> usize {
            work.iter()
                .map(|e| match e {
                    ColumnEvent::Domain(key, n) if *key == name => *n,
                    _ => 0,
                })
                .sum()
        };
        for cold in [true, false] {
            inspect::record_columns();
            assert!(veq(&left, &right));
            assert!(!disjoint.candidate(&source.borrow()));
            let work = inspect::columns();
            let layouts = 2 * usize::from(cold);
            assert_eq!(count(&work, "trace membership layouts bound"), layouts);
            assert_eq!(
                count(&work, "trace membership keys inspected"),
                layouts * WIDTH
            );
            assert_eq!(count(&work, "trace membership indexed lookups"), 2 * WIDTH);
            let probes = count(&work, "trace membership lookup probes");
            assert!((2 * WIDTH..=32 * WIDTH).contains(&probes));
            assert!(count(&work, "trace membership binding probes") <= 16 * layouts * WIDTH);
        }

        // Both directions of the merge proof must use the bound slots.
        // Its fallback updates the original slots without changing shape.
        inspect::record_columns();
        assert!(merges_to(&[&left, &right], &left));
        let merged = deep_merge(&left, &right);
        assert_eq!(
            merged.as_object().unwrap().borrow().shape_id(),
            Some(forward.id())
        );
        assert!(veq(&left, &merged));
        let work = inspect::columns();
        assert_eq!(count(&work, "trace membership layouts bound"), 0);
        assert_eq!(count(&work, "trace membership indexed lookups"), 5 * WIDTH);
        assert_eq!(count(&work, "trace merge slots borrowed"), WIDTH);
        assert!(count(&work, "trace membership lookup probes") <= 80 * WIDTH);

        let short = VariableMap::from_shape(reverse, vec![Variable::Null; WIDTH - 1]);
        assert!(disjoint.candidate(&short));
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
        root.plan(root.dense.clone(), &mut FastMap::default())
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
                    obj.push_unique(ordinal(i), v);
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
