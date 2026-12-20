//! Lane hint keys are not read sites. An indexed load, for example, can
//! read "xs" but request only the type of "xs[].price". Resolve these
//! paths against the expression's compact input order once.
use super::{layout, HashMap, ItemLayout, Key};
use crate::compiled::census::Census;
use smallvec::SmallVec;
use zen_expression::lane::{Column, Columns, HintSegment, Kind, Values};

pub(in crate::compiled::runtime) type Signature = SmallVec<[Kind; 16]>;

#[derive(Debug)]
pub(super) struct Plan {
    width: usize,
    direct: Box<[(usize, usize)]>,
    lists: Box<[ListHints]>,
}

type Hints = SmallVec<[(usize, Kind); 4]>;

#[derive(Debug)]
struct ListHints {
    input: usize,
    item: Item,
    site: layout::Site<Hints>,
    mixed: Option<Box<[(usize, usize)]>>,
}

// Field names, unlike column ordinals, belong to the *current* struct
// descriptor. Group sibling hints to inspect it once, even for a wide
// projection. Never inspect values, dictionary codes or validity masks.
#[derive(Debug, Default)]
struct Item {
    hint: Option<usize>,
    fields: HashMap<Key, (usize, Item)>,
    child: Option<Box<Item>>,
}

impl Plan {
    pub fn link(keys: &[String], columns: &HashMap<&str, usize>) -> Self {
        let mut direct = Vec::new();
        let mut lists = HashMap::<usize, Item>::default();
        for (hint, key) in keys.iter().enumerate() {
            // A real element hint can have the same spelling as a
            // different, literal input. Only its list owns the hint.
            let Some((root, path)) = HintSegment::first_item(key) else {
                if let Some(&input) = columns.get(key.as_str()) {
                    direct.push((hint, input));
                }
                continue;
            };
            let Some(&input) = columns.get(root.name) else {
                continue;
            };
            let mut item = lists.entry(input).or_default();
            for _ in 1..root.items {
                item = item.child.get_or_insert_with(Default::default);
            }
            if !path.is_empty() {
                for field in path.split('.').map(HintSegment::parse) {
                    let ordinal = item.fields.len();
                    let (_, member) = item
                        .fields
                        .entry(Key::from(field.name))
                        .or_insert_with(|| (ordinal, Item::default()));
                    item = member;
                    for _ in 0..field.items {
                        item = item.child.get_or_insert_with(Default::default);
                    }
                }
            }
            item.hint = Some(hint);
        }
        Self {
            width: keys.len(),
            direct: direct.into_boxed_slice(),
            lists: lists
                .into_iter()
                .map(|(input, item)| ListHints {
                    input,
                    item,
                    site: layout::Site::default(),
                    mixed: None,
                })
                .collect(),
        }
    }

    // Mixed item directories always expose exactly the packed field
    // order. Their immediate columns can change kind on each issue.
    // Containers inside dynamic cells have no typed child descriptors.
    pub fn with_mixed(mut self, packed: &[Option<super::Packed>]) -> Self {
        for list in &mut self.lists {
            let Some(plan) = packed.get(list.input).and_then(Option::as_ref) else {
                continue;
            };
            if plan.mixed.is_some() {
                list.mixed = Some(
                    plan.read
                        .fields()
                        .iter()
                        .enumerate()
                        .filter_map(|(slot, name)| {
                            let (_, field) = list.item.fields.get(name)?;
                            Some((slot, field.hint?))
                        })
                        .collect(),
                );
            }
        }
        self
    }

    pub fn signature<'d>(
        &self,
        columns: &Columns<'_>,
        kinds: &mut Signature,
        descriptor: impl Fn(usize) -> Option<ItemLayout<'d>>,
    ) {
        kinds.clear();
        kinds.resize(self.width, Kind::Dyn);
        for &(hint, index) in &self.direct {
            kinds[hint] = columns[index].1.kind();
        }
        for ListHints {
            input,
            item,
            site,
            mixed,
        } in &self.lists
        {
            let Some(child) = columns[*input].1.items() else {
                continue;
            };
            let layout = match child.values {
                Values::Struct { fields, .. }
                    if !item.fields.is_empty() && (mixed.is_some() || fields.len() > 4) =>
                {
                    descriptor(*input)
                }
                _ => None,
            };
            match (layout, child.values) {
                (Some(ItemLayout::Mixed), Values::Struct { fields, .. }) => {
                    let slots = mixed.as_deref().expect("linked mixed item hints");
                    Census::domain("Lane mixed field kinds", slots.len(), 0);
                    for &(slot, hint) in slots {
                        kinds[hint] = fields[slot].1.kind();
                    }
                }
                // Immutable, wide lists can share both positions and kinds.
                (Some(ItemLayout::Immutable(descriptor)), Values::Struct { fields, .. })
                    if fields.len() > 4 =>
                {
                    let hints = descriptor.item_hints(site, || {
                        layout::count("Lane item hints bound", 1);
                        let mut hints = Hints::new();
                        item.bind(child, &mut |i, kind| hints.push((i, kind)));
                        hints
                    });
                    for &(i, kind) in hints.iter() {
                        kinds[i] = kind;
                    }
                }
                _ => item.bind(child, &mut |i, kind| kinds[i] = kind),
            }
        }
    }
}

impl Item {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn bind(&self, column: Column<'_>, record: &mut impl FnMut(usize, Kind)) {
        if let Some(hint) = self.hint {
            record(hint, column.kind());
        }
        if let Some(child) = &self.child {
            if let Some(items) = column.items() {
                child.bind(items, record);
            }
        }
        if self.fields.is_empty() {
            return;
        }
        if let Values::Struct { fields, .. } = column.values {
            // Native fields can be reordered, removed or duplicated.
            // Match Column::field's first occurrence and stop as soon
            // as all requested fields have been seen.
            let mut remaining = self.fields.len();
            let mut seen: SmallVec<[bool; 16]> = smallvec::smallvec![false; remaining];
            let mut checked = 0;
            for (name, field) in fields {
                checked += 1;
                if let Some((ordinal, projection)) = self.fields.get(*name) {
                    if !std::mem::replace(&mut seen[*ordinal], true) {
                        projection.bind(*field, record);
                        remaining -= 1;
                        if remaining == 0 {
                            break;
                        }
                    }
                }
            }
            Census::movement("Lane item fields checked", checked, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::Descriptor;
    use zen_expression::lane::Dictionary;

    #[test]
    fn element_hints_belong_to_lists_even_with_identically_spelled_columns() {
        let keys = ["cart.n[]usd", "cart.n[]", "box[]id[].v[]name", "grid[][]"].map(String::from);
        let inputs = [
            ("cart.n[]usd", 0),
            ("cart.n[]", 1),
            ("cart.n", 2),
            ("box[]id", 3),
            ("grid", 4),
            ("grid[][]", 5),
        ];
        let plan = Plan::link(&keys, &inputs.into_iter().collect());
        let text = Column::new(Values::Strs(&["literal"]));
        let num = Column::new(Values::I64(&[1]));
        let list = Column::new(Values::List {
            offsets: &[0, 1],
            child: Dictionary::Column(&num),
        });
        let grid = Column::new(Values::List {
            offsets: &[0, 1],
            child: Dictionary::Column(&list),
        });
        let fields = [("v", num), ("v[]name", text)];
        let item = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let boxes = Column::new(Values::List {
            offsets: &[0, 1],
            child: Dictionary::Column(&item),
        });
        let columns = Columns::new(1)
            .column("cart.n[]usd", text)
            .column("cart.n[]", text)
            .column("cart.n", list)
            .column("box[]id", boxes)
            .column("grid", grid)
            .column("grid[][]", text);
        let mut kinds = Signature::new();
        plan.signature(&columns, &mut kinds, |_| None);
        assert_eq!(
            kinds.as_slice(),
            &[Kind::Str, Kind::Num, Kind::Str, Kind::Num]
        );
    }

    #[test]
    fn repeated_item_hints_belong_to_the_current_immutable_list() {
        let plan = Plan::link(&["xs[].x".into()], &[("xs", 0)].into_iter().collect());
        let n = Column::new(Values::I64(&[2]));
        let t = Column::new(Values::Strs(&["two"]));
        let left = [("a", t), ("b", n), ("c", t), ("d", n), ("x", n)];
        let right = [("a", t), ("b", n), ("c", t), ("d", n), ("x", t)];
        let absent = [("a", t), ("b", n), ("c", t), ("d", n), ("y", t)];
        let a = Descriptor::default();
        let b = Descriptor::default();
        let c = Descriptor::default();
        let mut kinds = Signature::new();
        for (fields, descriptor, kind, warm) in [
            (&left, &a, Kind::Num, false),
            (&left, &a, Kind::Num, true),
            (&right, &b, Kind::Str, false),
            (&absent, &c, Kind::Dyn, false),
            (&left, &a, Kind::Num, true),
            (&absent, &c, Kind::Dyn, true),
        ] {
            let item = Column::new(Values::Struct { fields, len: 1 });
            let list = Column::new(Values::List {
                offsets: &[0, 1],
                child: Dictionary::Column(&item),
            });
            let columns = Columns::new(1).column("xs", list);
            layout::record();
            plan.signature(&columns, &mut kinds, |_| {
                Some(ItemLayout::Immutable(descriptor))
            });
            assert_eq!(kinds.as_slice(), &[kind]);
            assert_eq!(
                layout::counts().contains(&("Lane item hints bound", 1)),
                !warm
            );
        }
    }

    #[test]
    fn nested_kinds_use_current_descriptors_and_clear_disappearing_hints() {
        let keys = ["xs[].price", "xs[].ok", "xs[].detail[].tag", "bias"].map(String::from);
        let plan = Plan::link(&keys, &[("bias", 0), ("xs", 1)].into_iter().collect());
        let num = Column::new(Values::I64(&[5]));
        let boolean = Column::new(Values::Bool {
            bits: &[1],
            offset: 0,
        });
        let text = Column::new(Values::Strs(&["A"]));
        let tags = [("tag", text)];
        let detail = Column::new(Values::Struct {
            fields: &tags,
            len: 1,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 1],
            child: Dictionary::Column(&detail),
        });
        let mut kinds = Signature::new();
        let mut check = |fields: &[(&str, Column<'_>)], expected: &[Kind]| {
            let item = Column::new(Values::Struct { fields, len: 1 });
            let values = Column::new(Values::List {
                offsets: &[0, 1],
                child: Dictionary::Column(&item),
            });
            let columns = Columns::new(1).column("bias", num).column("xs", values);
            plan.signature(&columns, &mut kinds, |_| None);
            assert_eq!(kinds.as_slice(), expected);
        };
        check(
            &[("price", num), ("ok", boolean), ("detail", list)],
            &[Kind::Num, Kind::Bool, Kind::Str, Kind::Num],
        );
        check(
            &[("ok", boolean), ("price", text), ("price", num)],
            &[Kind::Str, Kind::Bool, Kind::Dyn, Kind::Num],
        );
        check(
            &[("detail", list), ("price", num)],
            &[Kind::Num, Kind::Dyn, Kind::Str, Kind::Num],
        );
    }
}
