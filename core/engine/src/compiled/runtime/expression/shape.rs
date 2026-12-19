//! Lane hint keys are not read sites. An indexed load, for example, can
//! read "xs" but request only the type of "xs[].price". Resolve these
//! paths against the expression's compact input order once.
use super::{layout, Descriptor, HashMap, Key};
use crate::compiled::census::Census;
use smallvec::SmallVec;
use zen_expression::lane::{Column, Columns, Kind, Values};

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
            if let Some(&input) = columns.get(key.as_str()) {
                direct.push((hint, input));
                continue;
            }
            let Some((root, path)) = key.split_once("[]") else {
                continue;
            };
            let Some(&input) = columns.get(root) else {
                continue;
            };
            let mut item = lists.entry(input).or_default();
            if !path.is_empty() {
                let Some(path) = path.strip_prefix('.') else {
                    continue;
                };
                for field in path.split('.') {
                    let name = field.strip_suffix("[]").unwrap_or(field);
                    let ordinal = item.fields.len();
                    let (_, member) = item
                        .fields
                        .entry(Key::from(name))
                        .or_insert_with(|| (ordinal, Item::default()));
                    item = member;
                    if name != field {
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
                })
                .collect(),
        }
    }

    pub fn signature<'d>(
        &self,
        columns: &Columns<'_>,
        kinds: &mut Signature,
        descriptor: impl Fn(usize) -> Option<&'d Descriptor>,
    ) {
        kinds.clear();
        kinds.resize(self.width, Kind::Dyn);
        for &(hint, index) in &self.direct {
            kinds[hint] = columns[index].1.kind();
        }
        for ListHints { input, item, site } in &self.lists {
            let Some(child) = columns[*input].1.items() else {
                continue;
            };
            // Small descriptors are cheaper to inspect than to index. Do
            // not attach plans to temporary gathers or alternate views.
            if !item.fields.is_empty()
                && matches!(child.values, Values::Struct { fields, .. } if fields.len() > 4)
            {
                if let Some(descriptor) = descriptor(*input) {
                    let hints = descriptor.item_hints(site, || {
                        layout::count("Lane item hints bound", 1);
                        let mut hints = Hints::new();
                        item.bind(child, &mut |i, kind| hints.push((i, kind)));
                        hints
                    });
                    for &(i, kind) in hints.iter() {
                        kinds[i] = kind;
                    }
                    continue;
                }
            }
            item.bind(child, &mut |i, kind| kinds[i] = kind);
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
    use zen_expression::lane::Dictionary;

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
            plan.signature(&columns, &mut kinds, |_| Some(descriptor));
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
