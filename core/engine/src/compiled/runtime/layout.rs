//! A layout describes physical names in declaration order. It knows nothing
//! about cells, row counts, nulls, mutability, list descriptors or order masks.
//! Only names and positions survive an evaluation. A worker recognizes an
//! unfamiliar field vector once, then clones and selections lend the handle.
use super::{Census, Key};
use crate::compiled::core::special::Specialized;
use crate::compiled::leaf::Leaf;
use ahash::HashMap;
use smallvec::SmallVec;
use std::any::Any;
use std::cell::{OnceCell, RefCell};
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use zen_types::path::DotPath;

mod cache;
mod input;
mod item;
use cache::{Identity, Sites, Transitions};
pub(super) use input::columns;
pub(crate) use input::{ColumnSlot, InputSite, RawLayout, Record as NativeRecord};
pub(super) use item::Item;

// Tiny transient records are common in leaf policies, literals and single
// row execution. Direct slot comparisons do not require a map or a cache.
pub(super) const INLINE: usize = 4;
pub(super) type Slots = SmallVec<[usize; INLINE]>;
pub(super) type Reads = SmallVec<[super::data::Read; INLINE]>;

#[inline]
pub(super) fn count(operation: &'static str, fields: usize) {
    Census::movement(operation, fields, 0);
    #[cfg(test)]
    MEASURE.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push((operation, fields));
        }
    });
}

#[cfg(test)]
thread_local! {
    static MEASURE: RefCell<Option<Vec<(&'static str, usize)>>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn record() {
    MEASURE.with_borrow_mut(|log| *log = Some(Vec::new()));
}

#[cfg(test)]
pub(super) fn counts() -> Vec<(&'static str, usize)> {
    MEASURE.with_borrow_mut(|log| log.take().unwrap())
}

thread_local! {
    static HASH: ahash::RandomState = ahash::RandomState::default();
    static SHAPES: RefCell<Specialized<u64, Rc<Shape>, 32>> = RefCell::new(Default::default());
}

// A hash routes a candidate only. In particular two different paths with
// equal hashes must never share a missing-field proof or an import position.
fn intern<'s>(keys: impl Iterator<Item = &'s str>, own: impl Fn() -> Box<[Key]>) -> Rc<Shape> {
    let names: SmallVec<[&str; 16]> = keys.collect();
    count("layout names hashed", names.len());
    let hash = HASH.with(|state| state.hash_one(&names));
    let build = || Shape::new(own());
    let mut hit = true;
    let candidate = SHAPES.with_borrow_mut(|cache| {
        cache.get_or_insert_with(&hash, || {
            hit = false;
            build()
        })
    });
    if hit {
        count("layout names checked", names.len());
        if !candidate.names.iter().map(|name| name.as_ref()).eq(names) {
            count("layout collision rejected", 1);
            return build();
        }
        count("layout reuse", 1);
    }
    candidate
}

// Exact access uses the last occurrence (Data::read). Receiver writes
// use the first. A physical parent, including an opaque root, can precede
// or follow another parent of the same path. Respect declaration order.
struct Shape {
    names: Box<[Key]>,
    root: Option<usize>,
    positions: OnceCell<HashMap<Key, (usize, usize)>>,
    dotted: OnceCell<Box<[usize]>>,
    plans: Rc<Plans>,
    extensions: OnceCell<Box<RefCell<Transitions>>>,
}

impl Shape {
    fn new(names: Box<[Key]>) -> Rc<Self> {
        count("layout bound names", names.len());
        Rc::new(Self {
            root: names.iter().position(|key| key.is_empty()),
            names,
            positions: Default::default(),
            dotted: Default::default(),
            plans: Plans::new(),
            extensions: Default::default(),
        })
    }

    fn positions(&self) -> &HashMap<Key, (usize, usize)> {
        self.positions.get_or_init(|| {
            count("layout indexed fields", self.names.len());
            let mut positions = HashMap::default();
            positions.reserve(self.names.len());
            for (slot, key) in self.names.iter().enumerate() {
                positions.entry(key.clone()).or_insert((slot, slot)).1 = slot;
            }
            positions
        })
    }

    // Store one ordinal per dotted name, even for extremely deep paths.
    // Prefixes occupy one interval in lexical order. Only projecting all
    // descendants requires putting those ordinals back in physical order.
    fn below(&self, path: &str) -> &[usize] {
        let sorted = self.dotted.get_or_init(|| {
            count("layout indexed subtrees", self.names.len());
            let mut slots: Vec<_> = self
                .names
                .iter()
                .enumerate()
                .filter_map(|(i, key)| key.contains('.').then_some(i))
                .collect();
            slots.sort_unstable_by(|&a, &b| self.names[a].cmp(&self.names[b]));
            slots.into_boxed_slice()
        });
        let order = |slot: usize| {
            let name = self.names[slot].as_ref();
            match name.strip_prefix(path) {
                Some(tail) => tail.as_bytes().first().copied().unwrap_or(0).cmp(&b'.'),
                None => name.cmp(path),
            }
        };
        let start = sorted.partition_point(|&slot| order(slot).is_lt());
        let len = sorted[start..].partition_point(|&slot| order(slot).is_eq());
        &sorted[start..start + len]
    }
}

fn unique() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .unwrap_or(0)
}

struct Plans {
    id: usize,
    record: OnceCell<bool>,
    plain: OnceCell<bool>,
    sites: RefCell<Sites<Rc<dyn Any>>>,
}

impl Plans {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            id: unique(),
            record: Default::default(),
            plain: Default::default(),
            sites: Default::default(),
        })
    }
}

// Ordered cells and conditional writers append many names to a wide
// record. Keep the initial positions intact. Advance a plan identity only
// when a site actually requests it, by the exact appended names in order.
// Forks share this state until their first different insertion.
#[derive(Clone)]
struct Tail {
    versions: SmallVec<[usize; INLINE]>,
    slots: BTreeMap<Key, SmallVec<[usize; 1]>>,
    dotted: bool,
    bound: RefCell<(usize, Rc<Plans>)>,
}

impl Tail {
    // The field vector already owns the short suffix in order. Keep
    // only its prefix versions inline until it outgrows a bounded scan.
    fn append(&mut self, fields: &[(Key, Leaf<'_>)], key: &Key) {
        let slot = fields.len();
        self.versions.push(unique());
        self.dotted |= key.contains('.');
        if self.versions.len() <= INLINE {
            return;
        }
        if self.slots.is_empty() {
            count("layout tail fields promoted", INLINE);
            let start = slot - INLINE;
            for (offset, (name, _)) in fields[start..].iter().enumerate() {
                self.slots
                    .entry(name.clone())
                    .or_default()
                    .push(start + offset);
            }
        }
        self.slots.entry(key.clone()).or_default().push(slot);
    }

    fn inline(&self, end: usize) -> std::ops::Range<usize> {
        let len = if self.slots.is_empty() {
            self.versions.len()
        } else {
            0
        };
        end - len..end
    }

    fn matching<'s, 'a>(
        &'s self,
        fields: &'s Fields<'a>,
        key: &'s str,
    ) -> impl DoubleEndedIterator<Item = usize> + use<'s, 'a> {
        self.inline(fields.len())
            .filter(move |&i| fields[i].0.as_ref() == key)
            .chain(self.slots.get(key).into_iter().flatten().copied())
    }

    fn plans(&self, shape: &Shape, fields: &Fields<'_>) -> Rc<Plans> {
        let mut bound = self.bound.borrow_mut();
        if bound.0 < fields.len() {
            let mut extensions = shape.extensions.get_or_init(Default::default).borrow_mut();
            for (key, _) in &fields[bound.0..] {
                if bound.1.id == 0 {
                    break;
                }
                bound.1 = extensions.append(bound.1.id, key);
            }
            bound.0 = fields.len();
        }
        bound.1.clone()
    }

    fn below<'s, 'a>(
        &'s self,
        fields: &'s Fields<'a>,
        path: &'s str,
    ) -> impl Iterator<Item = usize> + use<'s, 'a> {
        let indexed = (!self.slots.is_empty()).then(|| self.indexed_below(path));
        self.inline(fields.len())
            .filter(move |&i| DotPath::under(&fields[i].0, path))
            .chain(indexed.into_iter().flatten())
    }

    fn indexed_below(&self, path: &str) -> impl Iterator<Item = usize> + '_ {
        let mut prefix = String::with_capacity(path.len() + 1);
        prefix.push_str(path);
        prefix.push('.');
        let range = self.slots.range::<str, _>((
            std::ops::Bound::Included(prefix.as_str()),
            std::ops::Bound::Unbounded,
        ));
        range
            .take_while(move |(key, _)| key.starts_with(&prefix))
            .flat_map(|(_, indices)| indices.iter().copied())
    }
}

// Allocate an identity only for sites that reach a cache. It travels with
// the Program. A worker can bind the site without sharing its Rc or cells.
// Clones edited during linking must start with a different identity.
#[derive(Debug)]
pub(crate) struct Site<T> {
    identity: OnceLock<Arc<Identity>>,
    kind: PhantomData<fn() -> T>,
}

impl<T> Default for Site<T> {
    fn default() -> Self {
        Self {
            identity: OnceLock::new(),
            kind: PhantomData,
        }
    }
}

impl<T> Clone for Site<T> {
    fn clone(&self) -> Self {
        Self::default()
    }
}

pub(crate) enum Bound<T> {
    Inline(T),
    Shared(Rc<T>),
}

impl<T> Deref for Bound<T> {
    type Target = T;

    fn deref(&self) -> &T {
        match self {
            Self::Inline(plan) => plan,
            Self::Shared(plan) => plan,
        }
    }
}

impl<T: 'static> Site<T> {
    fn identity(&self) -> &Arc<Identity> {
        self.identity.get_or_init(Identity::new)
    }

    // Public output vectors can be rearranged between reads. Check their
    // names every time and only reuse a plan on exact declaration order.
    pub(crate) fn for_names<'k>(
        &self,
        names: impl Iterator<Item = &'k Key> + Clone,
        build: impl FnOnce() -> T,
    ) -> Bound<T> {
        let shape = intern(names.clone().map(|k| k.as_ref()), || {
            names.clone().cloned().collect()
        });
        self.resolve(&shape.plans, build)
    }

    pub(super) fn bind(&self, fields: &Fields<'_>, build: impl FnOnce() -> T) -> Bound<T> {
        let Some(plans) = fields.plans() else {
            count("layout inline", fields.len());
            return Bound::Inline(build());
        };
        self.resolve(&plans, build)
    }

    // A linked record declaration can recur even at inline widths. Only
    // its ordered names, never its cells or order masks, enter the plan.
    pub(super) fn bind_ordered(&self, fields: &Fields<'_>, build: impl FnOnce() -> T) -> Bound<T> {
        self.resolve(&fields.ordered_plans(), build)
    }

    // One immutable structural item layout can supply many disjoint
    // parent selections. Even a narrow object needs a stable slot plan.
    pub(in crate::compiled) fn for_object(
        &self,
        object: &super::Object<'_>,
        build: impl FnOnce() -> T,
    ) -> Bound<T> {
        self.bind_ordered(&object.snapshot().fields, build)
    }

    fn resolve(&self, plans: &Plans, build: impl FnOnce() -> T) -> Bound<T> {
        let site = self.identity();
        if plans.id == 0 || site.id == 0 {
            return Bound::Inline(build());
        }
        if let Some(plan) = plans.sites.borrow().get(site) {
            count("layout binding hit", 1);
            return Bound::Shared(plan.downcast::<T>().expect("linked layout type"));
        }
        count("layout binding miss", 1);
        let plan = Rc::new(build());
        let retired = plans.sites.borrow_mut().insert(site, plan.clone());
        if retired != 0 {
            count("layout bindings retired", retired);
        }
        Bound::Shared(plan)
    }
}

#[test]
fn replacement_programs_can_still_bind_a_long_lived_shape() {
    let plans = Plans::new();
    let original = Site::<usize>::default();
    let held = original.resolve(&plans, || 77);
    for i in 0..2048 {
        let transient = Site::<usize>::default();
        assert_eq!(*transient.resolve(&plans, || i), i);
    }
    // A new program can bind once and reuse its result. The old bound
    // operand stays valid even when the cache no longer owns its entry.
    let next = Site::<usize>::default();
    assert_eq!(*next.resolve(&plans, || 99), 99);
    assert_eq!(*next.resolve(&plans, || unreachable!()), 99);
    assert_eq!(*held, 77);
    assert_eq!(*original.resolve(&plans, || 77), 77);
    assert_eq!(*original.resolve(&plans, || unreachable!()), 77);
}

// Keep payload-dependent decisions on a single immutable source version.
// No values, masks, or references to a caller belong in name-only plans.
#[derive(Default)]
pub(crate) struct ItemCache {
    plans: OnceCell<Rc<Plans>>,
}

impl std::fmt::Debug for ItemCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ItemCache").finish_non_exhaustive()
    }
}

impl ItemCache {
    pub(in crate::compiled) fn bind<T: 'static>(
        &self,
        site: &Site<T>,
        build: impl FnOnce() -> T,
    ) -> Bound<T> {
        site.resolve(self.plans.get_or_init(Plans::new), build)
    }
}

pub(crate) enum ItemLayout<'d> {
    Immutable(&'d Descriptor),
    Mixed,
}

// Immutable native columns and packed lists keep their descriptor for
// repeated member reads and mapped calls. It contains exactly the same
// ordered names as Fields. No leaf or borrowed descriptor enters the cache.
#[derive(Default)]
pub(crate) struct Descriptor {
    names: OnceCell<Rc<Shape>>,
    layered_items: OnceCell<bool>,
    native_lists: OnceCell<bool>,
    padded_receivers: OnceCell<bool>,
    // Unlike physical ordinals, Lane kinds belong to one immutable input
    // or packed list, never to a global shape with the same field names.
    hints: ItemCache,
}

impl std::fmt::Debug for Descriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Descriptor").finish_non_exhaustive()
    }
}

impl Descriptor {
    // An unmasked field is present even past its buffer (usually null).
    // Otherwise a padded ordinal can require an explicit empty receiver.
    // Check the metadata and non-monotone offsets once per immutable input.
    pub(super) fn padded_receivers(&self, mut list: zen_expression::lane::Column<'_>) -> bool {
        use zen_expression::lane::Values;
        *self.padded_receivers.get_or_init(|| {
            while let Values::Dict { values, .. } = list.values {
                list = values.column();
            }
            let Values::List { offsets, child } = list.values else {
                return false;
            };
            let Values::Struct { fields, len } = child.column().values else {
                return false;
            };
            if fields.iter().any(|(_, field)| Leaf::unmasked(*field)) {
                return false;
            }
            let mut inspected = 0;
            let padded = offsets.windows(2).any(|pair| {
                inspected += 1;
                pair[1] > pair[0] && pair[1] > 0 && pair[1] as usize > len
            });
            count("native list ends checked", inspected);
            padded
        })
    }

    // The same immutable source can be read as a whole parent before
    // any projected member has opened its receiver directory.
    pub(in crate::compiled) fn native_lists(
        &self,
        column: zen_expression::lane::Column<'_>,
    ) -> bool {
        #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
        fn contains(column: zen_expression::lane::Column<'_>) -> bool {
            use zen_expression::lane::Values;
            match column.values {
                Values::List { .. } => true,
                Values::Dict { values, .. } => contains(values.column()),
                Values::Struct { fields, .. } => fields.iter().any(|(_, field)| contains(*field)),
                _ => false,
            }
        }
        *self.native_lists.get_or_init(|| contains(column))
    }

    pub(in crate::compiled) fn layered_items(
        &self,
        child: zen_expression::lane::Column<'_>,
    ) -> bool {
        *self.layered_items.get_or_init(|| input::layered(child))
    }

    pub(in crate::compiled) fn layered_member(field: zen_expression::lane::Column<'_>) -> bool {
        input::layered(field)
    }

    pub(crate) fn record_slot(
        &self,
        fields: &[crate::compiled::leaf::Field<'_>],
        key: &str,
    ) -> Option<usize> {
        if fields.len() <= INLINE {
            return fields.iter().position(|(name, _, _)| name.as_str() == key);
        }
        let names = || fields.iter().map(|(name, _, _)| name.as_str());
        let layout = self
            .names
            .get_or_init(|| intern(names(), || names().map(Key::from).collect()));
        layout.positions().get(key).map(|pair| pair.0)
    }

    pub(in crate::compiled) fn item_hints<T: 'static>(
        &self,
        site: &Site<T>,
        bind: impl FnOnce() -> T,
    ) -> Bound<T> {
        self.hints.bind(site, bind)
    }

    // A repeated label is a row-dependent lookup. No single child,
    // including a scalar first child, proves the exposed member's shape.
    pub(in crate::compiled) fn member<'a>(
        &self,
        fields: &[(&str, zen_expression::lane::Column<'a>)],
        key: &str,
    ) -> Result<Option<zen_expression::lane::Column<'a>>, ()> {
        self.member_slot(fields, key)
            .map(|slot| slot.map(|i| fields[i].1))
    }

    pub(in crate::compiled) fn member_slot(
        &self,
        fields: &[(&str, zen_expression::lane::Column<'_>)],
        key: &str,
    ) -> Result<Option<usize>, ()> {
        if fields.len() <= INLINE {
            let mut matches = fields
                .iter()
                .enumerate()
                .filter(|(_, (name, _))| *name == key);
            let value = matches.next().map(|(slot, _)| slot);
            return if matches.next().is_some() {
                Err(())
            } else {
                Ok(value)
            };
        }
        let shape = self.column_shape(fields.iter().map(|(name, _)| DotPath::escape(name)));
        match shape.positions().get(DotPath::escape(key).as_ref()) {
            None => Ok(None),
            Some(&(first, last)) if first == last => Ok(Some(first)),
            _ => Err(()),
        }
    }

    // Scalar member reads and projected records must agree on the
    // spelling of a literal field, including dots and empty names.
    fn column_shape<'s>(
        &self,
        names: impl Iterator<Item = std::borrow::Cow<'s, str>>,
    ) -> &Rc<Shape> {
        self.names.get_or_init(|| {
            let names: SmallVec<[_; 16]> = names.collect();
            intern(names.iter().map(|k| k.as_ref()), || {
                names.iter().map(|k| Key::from(k.as_ref())).collect()
            })
        })
    }

    // A repeated name needs last-present precedence at each row.
    pub(super) fn projected_members<'a>(
        &self,
        fields: &[(&str, zen_expression::lane::Column<'a>)],
        projection: Option<&super::bindings::Projection>,
        select: impl FnMut(usize) -> Leaf<'a>,
    ) -> Option<Fields<'a>> {
        let names = fields.iter().map(|(name, _)| DotPath::escape(name));
        let repeated = if fields.len() <= INLINE {
            fields
                .iter()
                .enumerate()
                .any(|(i, (key, _))| fields[..i].iter().any(|(other, _)| other == key))
        } else {
            self.column_shape(names.clone()).positions().len() != fields.len()
        };
        (!repeated).then(|| self.columns(names, projection, select))
    }

    pub(super) fn columns<'a, 's>(
        &self,
        names: impl ExactSizeIterator<Item = std::borrow::Cow<'s, str>>,
        projection: Option<&super::bindings::Projection>,
        mut select: impl FnMut(usize) -> Leaf<'a>,
    ) -> Fields<'a> {
        if names.len() <= INLINE {
            return names
                .enumerate()
                .filter(|(_, name)| projection.is_none_or(|p| p.includes(name)))
                .map(|(i, name)| (Key::from(name.as_ref()), select(i)))
                .collect::<Vec<_>>()
                .into();
        }
        let shape = self.column_shape(names);
        if let Some(projection) = projection {
            let slots = projection.selected.resolve(&shape.plans, || {
                count("item projection fields scanned", shape.names.len());
                shape
                    .names
                    .iter()
                    .enumerate()
                    .filter_map(|(i, key)| projection.includes(key).then_some(i))
                    .collect()
            });
            if slots.len() != shape.names.len() {
                return slots
                    .iter()
                    .map(|&i| (shape.names[i].clone(), select(i)))
                    .collect::<Vec<_>>()
                    .into();
            }
        }
        Fields {
            values: shape
                .names
                .iter()
                .enumerate()
                .map(|(i, k)| (k.clone(), select(i)))
                .collect(),
            layout: OnceCell::from(shape.clone()),
            tail: None,
        }
    }
}

// A writer index can be lent across exact assignments and append-only
// table cells. A same-width reordering, or divergent append in a sibling
// selection, must invalidate it even when all queried keys still exist.
pub(super) enum Prefix {
    Inline(SmallVec<[Key; INLINE]>),
    Known(usize),
}

impl Prefix {
    pub fn matches(&self, fields: &Fields<'_>, width: usize) -> bool {
        if fields.len() < width {
            return false;
        }
        match self {
            Self::Inline(keys) => keys.iter().eq(fields[..width].iter().map(|(k, _)| k)),
            Self::Known(id) => *id != 0 && fields.version(width) == Some(*id),
        }
    }
}

// The only way to get a mutable key, reorder or remove a field is through
// DerefMut, which forgets the structure first. Leaf-only changes never
// invalidate positions. Selecting rows preserves the same name sequence.
#[derive(Clone)]
pub(crate) struct Fields<'a> {
    values: Vec<(Key, Leaf<'a>)>,
    layout: OnceCell<Rc<Shape>>,
    tail: Option<Rc<Tail>>,
}

impl std::fmt::Debug for Fields<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.values, f)
    }
}

impl<'a> From<Vec<(Key, Leaf<'a>)>> for Fields<'a> {
    fn from(values: Vec<(Key, Leaf<'a>)>) -> Self {
        Self {
            values,
            layout: OnceCell::new(),
            tail: None,
        }
    }
}

impl<'a> Deref for Fields<'a> {
    type Target = Vec<(Key, Leaf<'a>)>;

    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl DerefMut for Fields<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.layout.take();
        self.tail = None;
        &mut self.values
    }
}

impl<'a> IntoIterator for Fields<'a> {
    type Item = (Key, Leaf<'a>);
    type IntoIter = std::vec::IntoIter<Self::Item>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.into_iter()
    }
}

impl<'f, 'a> IntoIterator for &'f Fields<'a> {
    type Item = &'f (Key, Leaf<'a>);
    type IntoIter = std::slice::Iter<'f, (Key, Leaf<'a>)>;

    fn into_iter(self) -> Self::IntoIter {
        self.values.iter()
    }
}

impl<'a> Fields<'a> {
    // Registers may represent the root only when no two declarations
    // can replace or shadow each other. This proof is shared by all
    // blocks using this exact layout, including its appended fields.
    pub(super) fn record_layout(&self) -> bool {
        if self.len() < 2 {
            return true;
        }
        let prove = || {
            count("root layout fields", self.len());
            self.root().is_none()
                && super::data::overlaps(self.iter().map(|(k, _)| k.as_ref()), true).is_empty()
        };
        match self.plans() {
            Some(plans) if plans.id != 0 => *plans.record.get_or_init(prove),
            _ => prove(),
        }
    }

    // A ranked root edit can only be emitted independently when no
    // escaped field can name that root or install a descendant beneath it.
    pub(super) fn plain_trace_fields(&self) -> bool {
        let prove = || {
            count("trace root layout fields", self.len());
            self.iter().all(|(key, _)| DotPath::plain(key))
        };
        match self.plans() {
            Some(plans) if plans.id != 0 => *plans.plain.get_or_init(prove),
            _ => prove(),
        }
    }

    fn ordered_shape(&self) -> &Shape {
        self.layout
            .get_or_init(|| {
                intern(self.values.iter().map(|(k, _)| k.as_ref()), || {
                    self.values.iter().map(|(k, _)| k.clone()).collect()
                })
            })
            .as_ref()
    }

    fn shape(&self) -> Option<&Shape> {
        (self.len() > INLINE).then(|| self.ordered_shape())
    }

    fn ordered_plans(&self) -> Rc<Plans> {
        let shape = self.ordered_shape();
        self.tail
            .as_ref()
            .map_or_else(|| shape.plans.clone(), |tail| tail.plans(shape, self))
    }

    fn plans(&self) -> Option<Rc<Plans>> {
        (self.len() > INLINE).then(|| self.ordered_plans())
    }

    fn version(&self, width: usize) -> Option<usize> {
        let shape = self.shape()?;
        let extra = width.checked_sub(shape.names.len())?;
        if extra == 0 {
            Some(shape.plans.id)
        } else {
            self.tail.as_ref()?.versions.get(extra - 1).copied()
        }
    }

    pub(super) fn prefix(&self) -> Prefix {
        match self.version(self.len()) {
            Some(id) => Prefix::Known(id),
            None => Prefix::Inline(self.iter().map(|(k, _)| k.clone()).collect()),
        }
    }

    pub(super) fn push(&mut self, entry: (Key, Leaf<'a>)) {
        if let Some(shape) = self.layout.get() {
            let slot = self.values.len();
            let tail = self.tail.get_or_insert_with(|| {
                Rc::new(Tail {
                    versions: SmallVec::new(),
                    slots: BTreeMap::new(),
                    dotted: false,
                    bound: RefCell::new((slot, shape.plans.clone())),
                })
            });
            Rc::make_mut(tail).append(&self.values, &entry.0);
            count("layout appended fields", 1);
        }
        self.values.push(entry);
    }

    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = (&Key, &mut Leaf<'a>)> {
        self.values.iter_mut().map(|(key, leaf)| (&*key, leaf))
    }

    pub(crate) fn leaf_mut(&mut self, slot: usize) -> &mut Leaf<'a> {
        &mut self.values[slot].1
    }

    pub(super) fn map(&self, mut select: impl FnMut(&Leaf<'a>) -> Leaf<'a>) -> Self {
        let values = self
            .values
            .iter()
            .map(|(key, leaf)| (key.clone(), select(leaf)))
            .collect();
        Self {
            values,
            layout: self.layout.clone(),
            tail: self.tail.clone(),
        }
    }

    pub(super) fn root(&self) -> Option<usize> {
        match self.shape() {
            Some(shape) => shape
                .root
                .or_else(|| self.tail.as_ref()?.matching(self, "").next()),
            None => self.values.iter().position(|(k, _)| k.is_empty()),
        }
    }

    pub(crate) fn first_slot(&self, key: &str) -> Option<usize> {
        match self.shape() {
            Some(shape) => shape
                .positions()
                .get(key)
                .map(|pair| pair.0)
                .or_else(|| self.tail.as_ref()?.matching(self, key).next()),
            None => self.values.iter().position(|(k, _)| k.as_ref() == key),
        }
    }

    pub(crate) fn last_slot(&self, key: &str) -> Option<usize> {
        match self.shape() {
            Some(shape) => self
                .tail
                .as_ref()
                .and_then(|t| t.matching(self, key).next_back())
                .or_else(|| shape.positions().get(key).map(|pair| pair.1)),
            None => self.values.iter().rposition(|(k, _)| k.as_ref() == key),
        }
    }

    pub(super) fn ancestor(&self, key: &str, last: bool) -> Option<usize> {
        if key.is_empty() {
            return None;
        }
        if self.len() <= INLINE {
            let parent = |(name, _): &(Key, Leaf<'a>)| name.is_empty() || DotPath::under(key, name);
            return if last {
                self.iter().rposition(parent)
            } else {
                self.iter().position(parent)
            };
        }
        let mut parent = if last {
            self.last_slot("")
        } else {
            self.root()
        };
        for (end, _) in key.match_indices('.') {
            let key = &key[..end];
            if last {
                parent = parent.max(self.last_slot(key));
            } else if let Some(slot) = self.first_slot(key) {
                parent = Some(parent.map_or(slot, |i| i.min(slot)));
            }
        }
        parent
    }

    pub(crate) fn receiver(&self, key: &str) -> Option<usize> {
        let exact = self.first_slot(key);
        match (self.ancestor(key, false), exact) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(super) fn descendants(&self, path: &str) -> Slots {
        let Some(shape) = self.shape() else {
            return self
                .iter()
                .enumerate()
                .filter_map(|(i, (key, _))| DotPath::under(key, path).then_some(i))
                .collect();
        };
        let mut slots = Slots::from_slice(shape.below(path));
        if let Some(tail) = self.tail.as_ref().filter(|tail| tail.dotted) {
            slots.extend(tail.below(self, path));
        }
        slots.sort_unstable();
        slots
    }

    pub(super) fn below(&self, path: &str) -> bool {
        match self.shape() {
            Some(shape) => {
                !shape.below(path).is_empty()
                    || self
                        .tail
                        .as_ref()
                        .is_some_and(|t| t.dotted && t.below(self, path).next().is_some())
            }
            None => self.iter().any(|(key, _)| DotPath::under(key, path)),
        }
    }

    pub(super) fn within(&self, path: &str) -> Option<usize> {
        let Some(shape) = self.shape() else {
            return self.iter().position(|(k, _)| DotPath::within(k, path));
        };
        let mut first = self.first_slot(path);
        if first == Some(0) {
            return first;
        }
        if let Some(&slot) = shape.below(path).iter().min() {
            first = Some(first.map_or(slot, |i| i.min(slot)));
        }
        if first.is_none_or(|i| i >= shape.names.len()) {
            if let Some(tail) = self.tail.as_ref().filter(|t| t.dotted) {
                if let Some(slot) = tail.below(self, path).min() {
                    first = Some(first.map_or(slot, |i| i.min(slot)));
                }
            }
        }
        first
    }
}

#[cfg(test)]
mod tail_tests {
    use super::*;

    fn entry(key: &str) -> (Key, Leaf<'static>) {
        (Key::from(key), Leaf::nulls(1))
    }

    #[test]
    fn short_extensions_promote_once_and_keep_duplicate_and_subtree_order() {
        let mut fields: Fields<'_> = ["p.base", "a", "b", "c", "d"].map(entry).to_vec().into();
        let base = fields.prefix();
        record();
        for key in ["q.b", "q.b", "", "q.a"] {
            fields.push(entry(key));
            let tail = fields.tail.as_ref().unwrap();
            assert!(tail.slots.is_empty());
            assert!(!tail.versions.spilled());
        }
        assert_eq!(fields.root(), Some(7));
        assert_eq!(fields.first_slot("q.b"), Some(5));
        assert_eq!(fields.last_slot("q.b"), Some(6));
        assert_eq!(fields.ancestor("q.b.x", false), Some(5));
        assert_eq!(fields.ancestor("q.b.x", true), Some(7));
        assert_eq!(fields.within("q"), Some(5));
        assert!(fields.below("q"));
        assert!(!fields.below("q.b"));
        assert_eq!(fields.descendants("q").as_slice(), &[5, 6, 8]);
        let short = fields.clone();
        let prefix = short.prefix();
        for key in ["q.a", "p.base", "", "q.b.x", "q!other"] {
            fields.push(entry(key));
        }
        for i in 0..128 {
            fields.push(entry(&format!("other.{i}")));
        }
        let tail = fields.tail.as_ref().unwrap();
        assert!(tail.inline(fields.len()).is_empty());
        assert!(tail.versions.spilled());
        assert!(short.tail.as_ref().unwrap().slots.is_empty());
        assert!(base.matches(&fields, 5));
        assert!(prefix.matches(&fields, short.len()));
        assert_eq!(fields.root(), Some(7));
        assert_eq!(fields.last_slot(""), Some(11));
        assert_eq!(fields.first_slot("p.base"), Some(0));
        assert_eq!(fields.last_slot("p.base"), Some(10));
        assert_eq!(fields.last_slot("q.a"), Some(9));
        assert_eq!(fields.descendants("q").as_slice(), &[5, 6, 8, 9, 12]);
        assert_eq!(fields.within("q"), Some(5));
        assert!(fields.below("q.b"));
        assert_eq!(fields.first_slot("other.127"), Some(fields.len() - 1));
        let log = counts();
        assert_eq!(
            log.iter()
                .filter(|(op, _)| *op == "layout tail fields promoted")
                .count(),
            1
        );
        assert!(!log.iter().any(|(op, _)| *op == "layout names hashed"));
    }

    #[test]
    fn short_forks_keep_prefix_lineage_and_bind_only_equal_name_sequences() {
        let mut base: Fields<'_> = vec![entry("a")].into();
        base.ordered_shape();
        let initial = base.prefix();
        base.push(entry("b"));
        base.push(entry("c"));
        let extend = |first, second| {
            let mut fields = base.map(Clone::clone);
            fields.push(entry(first));
            fields.push(entry(second));
            fields
        };
        let left = extend("x", "y");
        let right = extend("y", "x");
        let equal = extend("x", "y");
        let site = Site::<usize>::default();
        assert_eq!(*site.bind(&left, || left.last_slot("x").unwrap()), 3);
        assert_eq!(*site.bind(&right, || right.last_slot("x").unwrap()), 4);
        assert_eq!(*site.bind(&equal, || unreachable!()), 3);
        let prefix = left.prefix();
        assert!(initial.matches(&right, 1));
        assert!(!prefix.matches(&right, left.len()));
        assert!(!prefix.matches(&equal, left.len()));
        let mut edited = left.clone();
        *edited.leaf_mut(3) = Leaf::nulls(2);
        assert!(prefix.matches(&edited, left.len()));
        edited.swap(3, 4);
        assert!(edited.tail.is_none());
        assert!(!prefix.matches(&edited, left.len()));
        assert_eq!(*site.bind(&edited, || edited.last_slot("x").unwrap()), 4);
        assert_eq!(*site.bind(&left, || unreachable!()), 3);
    }
}
