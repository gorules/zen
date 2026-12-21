//! Object keys and their order are immutable for a VariableMap shape ID.
//! Replacing a value can change its kind, validity or aliases, never its
//! slot. Do not keep the source shape (and its parent chain) or any cells.
use super::{
    count, intern, Fields, Key, OnceCell, Rc, RefCell, Shape, Sites, Slots, SmallVec, Specialized,
    INLINE,
};
use crate::compiled::leaf::Leaf;
use crate::compiled::runtime::bindings::Projection;
use zen_types::path::DotPath;
use zen_types::variable::Shape as ObjectShape;

thread_local! {
    static PLAIN: RefCell<Specialized<u64, bool, 128>> = RefCell::new(Default::default());
    static ITEMS: RefCell<Specialized<u64, Rc<Bindings>, 128>> = RefCell::new(Default::default());
}

#[derive(Default)]
struct Bindings {
    all: OnceCell<Rc<Item>>,
    selected: RefCell<Sites<Rc<Item>>>,
}

pub(in crate::compiled::runtime) struct Item {
    id: u64,
    slots: Slots,
    names: SmallVec<[Key; INLINE]>,
    output: Option<Rc<Shape>>,
}

impl Item {
    // The named receiver's nonempty requirement is checked separately.
    // An escaped key anywhere in the object requires the general path,
    // even if a particular projection would have skipped that key.
    pub fn plain_slots(shape: &ObjectShape, width: usize, last: &mut Option<u64>) -> bool {
        if shape.len() != width {
            return false;
        }
        if *last == Some(shape.id()) {
            return true;
        }
        if !Self::plain(shape) {
            return false;
        }
        *last = Some(shape.id());
        true
    }

    fn plain(shape: &ObjectShape) -> bool {
        PLAIN.with_borrow_mut(|cache| {
            if let Some(plain) = cache.get(&shape.id()) {
                count("list shape hit", 1);
                return plain;
            }
            // Hand-built maps can contain a repeated label. VariableMap
            // reads the first occurrence, but a packed column would keep
            // the last. Validate once for every use of this shape.
            let mut seen = ahash::HashSet::default();
            let mut scanned = 0;
            let plain = shape.keys().iter().enumerate().all(|(i, key)| {
                scanned += 1;
                DotPath::plain(key.as_str())
                    && if shape.len() <= INLINE {
                        !shape.keys()[..i].contains(key)
                    } else {
                        seen.insert(key)
                    }
            });
            count("list shape keys scanned", scanned);
            count("member keys checked", scanned);
            cache.insert_new(shape.id(), plain);
            plain
        })
    }

    pub fn bind(shape: &ObjectShape, projection: Option<&Projection>) -> Option<Rc<Self>> {
        let build = || {
            if !Self::plain(shape) {
                return None;
            }
            let mut slots = Slots::new();
            let mut names = SmallVec::<[Key; INLINE]>::new();
            for (slot, key) in shape.keys().iter().enumerate() {
                let key = key.as_str();
                if projection.is_none_or(|p| p.plain_name(key).is_some()) {
                    slots.push(slot);
                    names.push(Key::from(key));
                }
            }
            count("list projection keys scanned", shape.len());
            let output = (names.len() > INLINE).then(|| {
                intern(names.iter().map(Key::as_ref), || {
                    names.iter().cloned().collect()
                })
            });
            Some(Rc::new(Self {
                id: shape.id(),
                slots,
                names,
                output,
            }))
        };
        // A linked site, including a separately linked trace projection,
        // is immutable. Clones get fresh IDs. Zero means IDs ran out.
        let site = projection.map(|p| p.selected.identity());
        if site.is_some_and(|site| site.id == 0) {
            return build();
        }
        let bindings =
            ITEMS.with_borrow_mut(|cache| cache.get_or_insert_with(&shape.id(), Default::default));
        let found = match site {
            Some(site) => bindings.selected.borrow().get(site),
            None => bindings.all.get().cloned(),
        };
        if let Some(item) = found {
            count("list projection hit", 1);
            return Some(item);
        }
        let item = build()?;
        if let Some(site) = site {
            let retired = bindings.selected.borrow_mut().insert(site, item.clone());
            if retired > 0 {
                count("list projections retired", retired);
            }
        } else {
            bindings.all.get_or_init(|| item.clone());
        }
        Some(item)
    }

    pub fn matches(&self, shape: &ObjectShape) -> bool {
        self.id == shape.id()
    }

    pub fn compatible(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.output, &other.output) {
            if Rc::ptr_eq(a, b) {
                return true;
            }
        }
        self.names == other.names
    }

    // Return source slots in the existing output order. A new or reordered
    // name cannot be represented by a gap in that order.
    pub fn subset(&self, source: &Self) -> Option<SmallVec<[Option<usize>; INLINE]>> {
        if source.names.len() >= self.names.len() {
            return None;
        }
        let mut next = 0;
        let slots = self
            .names
            .iter()
            .map(|name| {
                if source.names.get(next) != Some(name) {
                    return None;
                }
                let slot = source.slots[next];
                next += 1;
                Some(slot)
            })
            .collect();
        (next == source.names.len()).then_some(slots)
    }

    pub fn slots(&self) -> &[usize] {
        &self.slots
    }

    pub fn fields<'a>(&self, values: impl ExactSizeIterator<Item = Leaf<'a>>) -> Fields<'a> {
        debug_assert_eq!(self.names.len(), values.len());
        Fields {
            values: self.names.iter().cloned().zip(values).collect(),
            layout: self
                .output
                .clone()
                .map_or_else(OnceCell::new, OnceCell::from),
            tail: None,
        }
    }
}

#[test]
fn projected_members_of_one_shape_do_not_compete_for_shape_slots() {
    use crate::compiled::runtime::layout;
    use zen_expression::Variable;
    use zen_types::variable::VariableMap;

    let mut object = VariableMap::new();
    object.insert_new_str("x", Variable::Null);
    object.insert_new_str("y", Variable::Null);
    let shape = object.shape().unwrap();
    let mut x = Projection::default();
    x.add("x");
    let mut both = x.clone();
    both.add("y");
    let sites: Vec<_> = (0..1100)
        .map(|i| if i % 2 == 0 { x.clone() } else { both.clone() })
        .collect();
    for warm in [false, true] {
        layout::record();
        for (i, projection) in sites.iter().enumerate() {
            let item = Item::bind(shape, Some(projection)).unwrap();
            let expected: &[usize] = if i % 2 == 0 { &[0] } else { &[0, 1] };
            assert_eq!(item.slots(), expected);
        }
        let work = layout::counts();
        if warm {
            assert_eq!(work, vec![("list projection hit", 1); sites.len()]);
        }
    }
}

#[test]
fn rotating_plans_do_not_keep_input_shapes_alive() {
    use zen_expression::Variable;
    use zen_types::variable::VariableMap;

    let bind = |key: &str| {
        let mut object = VariableMap::new();
        object.insert_new_str(key, Variable::Null);
        let shape = object.shape().unwrap();
        (Item::bind(shape, None).unwrap(), Rc::downgrade(shape))
    };
    let (held, source) = bind("first");
    assert!(source.upgrade().is_none());
    for i in 0..256 {
        bind(&format!("shape{i}"));
    }
    assert!(ITEMS.with_borrow(|cache| cache.get(&held.id).is_none()));
    assert_eq!(held.names[0].as_ref(), "first");
    assert_eq!(held.slots(), &[0]);
}
