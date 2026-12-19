//! Object keys and their order are immutable for a VariableMap shape ID.
//! Replacing a value can change its kind, validity or aliases, never its
//! slot. Do not keep the source shape (and its parent chain) or any cells.
use super::{
    count, intern, Fields, Key, OnceCell, Rc, RefCell, Shape, Slots, SmallVec, Specialized, INLINE,
};
use crate::compiled::leaf::Leaf;
use crate::compiled::runtime::bindings::Projection;
use zen_types::path::DotPath;
use zen_types::variable::Shape as ObjectShape;

thread_local! {
    static PLAIN: RefCell<Specialized<u64, bool, 128>> = RefCell::new(Default::default());
    static ITEMS: RefCell<Specialized<(u64, Option<usize>), Rc<Item>, 128>> =
        RefCell::new(Default::default());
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
    pub fn plain(shape: &ObjectShape) -> bool {
        PLAIN.with_borrow_mut(|cache| {
            if let Some(plain) = cache.get(&shape.id()) {
                count("list shape hit", 1);
                return plain;
            }
            let mut scanned = 0;
            let plain = shape.keys().iter().all(|key| {
                scanned += 1;
                DotPath::plain(key.as_str())
            });
            count("list shape keys scanned", scanned);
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
        let site = projection.map(|p| p.selected.id);
        if site == Some(0) {
            return build();
        }
        ITEMS.with_borrow_mut(|cache| {
            let key = (shape.id(), site);
            if let Some(item) = cache.get(&key) {
                count("list projection hit", 1);
                return Some(item);
            }
            let item = build()?;
            let retired = cache.insert_new(key, item.clone());
            if retired != 0 {
                count("list projections retired", retired);
            }
            Some(item)
        })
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

    pub fn slots(&self) -> &[usize] {
        &self.slots
    }

    pub fn names(&self) -> &[Key] {
        &self.names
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
    assert!(ITEMS.with_borrow(|cache| cache.get(&(held.id, None)).is_none()));
    assert_eq!(held.names()[0].as_ref(), "first");
    assert_eq!(held.slots(), &[0]);
}
