//! Literal struct views over escaped record paths. A map reopens the flat
//! fields directly. Only consumers of a whole item need this hierarchy.
use super::{Bits, Column, Field, Leaf, OnceCell, Rc, Values, Variable, VariableMap};
use zen_types::path::DotPath;

type Mask = Rc<[u64]>;
type Columns<'c> = Vec<(&'c str, Column<'c>)>;

// A Lane struct borrows a slice of (name, column) pairs. Keep that slice
// with the members it borrows, including the masks for implicit parents.
// No descriptor borrows its enclosing record or an execution frame.
self_cell::self_cell!(
    struct View<'a> {
        owner: Rc<[Member<'a>]>,
        #[covariant]
        dependent: Columns,
    }
);

pub(crate) struct Group<'a> {
    pub(in crate::compiled::leaf) members: Rc<[Member<'a>]>,
    pub(in crate::compiled::leaf) slots: Vec<(usize, Mask)>,
    columns: OnceCell<View<'a>>,
    names: OnceCell<ahash::HashMap<Box<str>, usize>>,
}

impl std::fmt::Debug for Group<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Group")
            .field("fields", &self.members.len())
            .finish()
    }
}

pub(in crate::compiled::leaf) struct Member<'a> {
    // Dense identity inside this immutable hierarchy. Zero is the item.
    pub id: usize,
    pub name: Box<str>,
    pub present: Mask,
    pub source: Source<'a>,
    cells: OnceCell<Vec<Variable>>,
}

pub(in crate::compiled::leaf) enum Source<'a> {
    Field(Leaf<'a>),
    Children(Group<'a>),
}

impl<'a> Group<'a> {
    pub(crate) fn new(fields: &[Field<'a>]) -> Self {
        Self::group(
            fields
                .iter()
                .map(|(path, leaf, mask)| (path.as_str(), leaf, mask)),
            &mut 0,
        )
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn group<'c>(
        paths: impl Iterator<Item = (&'c str, &'c Leaf<'a>, &'c Mask)>,
        next: &mut usize,
    ) -> Self
    where
        'a: 'c,
    {
        let mut indices = ahash::HashMap::default();
        let mut groups = Vec::new();
        let mut slots: Vec<(usize, Mask)> = Vec::new();
        // The first live descendant fixes a parent's position separately
        // for each item. Later siblings only add newly present items.
        for (path, leaf, mask) in paths {
            let (key, tail) = path.split_once('.').unwrap_or((path, ""));
            let index = *indices.entry(key).or_insert_with(|| {
                groups.push((key, None::<Mask>, Vec::new()));
                groups.len() - 1
            });
            let (_, seen, parts) = &mut groups[index];
            parts.push((tail, leaf, mask));
            if let Some(seen) = seen {
                if !mask
                    .iter()
                    .zip(seen.iter())
                    .any(|(new, old)| new & !old != 0)
                {
                    continue;
                }
                let mut added = mask.to_vec();
                for (new, old) in added.iter_mut().zip(Rc::make_mut(seen)) {
                    *new &= !*old;
                    *old |= *new;
                }
                if let Some((last, bits)) = slots.last_mut() {
                    if *last == index {
                        Bits::or(Rc::make_mut(bits), &added);
                        continue;
                    }
                }
                slots.push((index, added.into()));
            } else {
                *seen = Some(mask.clone());
                slots.push((index, mask.clone()));
            }
        }
        let members = groups
            .into_iter()
            .map(|(key, present, parts)| {
                let source = if parts[0].0.is_empty() {
                    debug_assert!(parts.iter().all(|(path, _, _)| path.is_empty()));
                    Source::Field(parts[0].1.clone())
                } else {
                    debug_assert!(parts.iter().all(|(path, _, _)| !path.is_empty()));
                    Source::Children(Self::group(parts.into_iter(), next))
                };
                *next += 1;
                Member {
                    id: *next,
                    name: DotPath::unescape(key).into(),
                    present: present.unwrap(),
                    source,
                    cells: OnceCell::new(),
                }
            })
            .collect();
        Self {
            members,
            slots,
            columns: OnceCell::new(),
            names: OnceCell::new(),
        }
    }

    pub(super) fn uniform(&self) -> bool {
        self.slots.len() == self.members.len()
    }

    pub(super) fn slot(&self, name: &str) -> Option<usize> {
        if self.members.len() <= 4 {
            return self.members.iter().position(|m| &*m.name == name);
        }
        self.names
            .get_or_init(|| {
                crate::compiled::census::Census::domain(
                    "packed member names",
                    self.members.len(),
                    0,
                );
                self.members
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (m.name.clone(), i))
                    .collect()
            })
            .get(name)
            .copied()
    }

    pub(crate) fn keys(&self, row: usize) -> Vec<Variable> {
        self.slots
            .iter()
            .filter(|(_, present)| Bits::get(present, row))
            .map(|(index, _)| Variable::String(self.members[*index].name.as_ref().into()))
            .collect()
    }

    fn columns(&self, count: usize) -> &[(&str, Column<'_>)] {
        self.columns
            .get_or_init(|| {
                View::new(self.members.clone(), |members| {
                    members
                        .iter()
                        .map(|m| (&*m.name, m.column(count)))
                        .collect()
                })
            })
            .borrow_dependent()
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn object(&self, item: usize) -> Variable {
        let mut map = VariableMap::with_capacity(self.members.len());
        for (index, mask) in &self.slots {
            if Bits::get(mask, item) {
                let member = &self.members[*index];
                map.insert_str(&member.name, member.materialize(item));
            }
        }
        Variable::from_object(map)
    }
}

impl Member<'_> {
    fn materialize(&self, item: usize) -> Variable {
        match &self.source {
            Source::Field(leaf) => leaf.materialize(item),
            Source::Children(group) => group.object(item),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(super) fn column<'c>(&'c self, count: usize) -> Column<'c> {
        let values = match &self.source {
            Source::Children(group) if group.uniform() => Some(Values::Struct {
                fields: group.columns(count),
                len: count,
            }),
            Source::Field(leaf) => {
                let column = leaf
                    .object_column()
                    .unwrap_or_else(|| leaf.materialize_lane_column());
                let exact = column.validity.is_none_or(|(bits, at)| {
                    (0..count).all(|i| !Bits::get(&self.present, i) || Bits::get(bits, at + i))
                });
                exact.then_some(column.values)
            }
            _ => None,
        };
        // A struct column has one field order and one mask per field. If
        // the order varies, or a payload has invalid but explicitly present
        // nulls, adapt just this member for a whole-value column consumer.
        let values = values.unwrap_or_else(|| {
            Values::Any(self.cells.get_or_init(|| {
                crate::compiled::census::Census::domain(
                    "record member cells",
                    count,
                    size_of::<Variable>(),
                );
                (0..count).map(|i| self.materialize(i)).collect()
            }))
        });
        if Bits::full(&self.present, 0, count) {
            Column::new(values)
        } else {
            Column::with_validity(values, &self.present, 0)
        }
    }
}

impl Leaf<'_> {
    // A merged member and an implicit dotted parent use the same struct
    // view. Split ranks need a per-row key order. Stored receivers must
    // remain opaque so reading another alias still returns the same handle.
    pub(crate) fn object_column(&self) -> Option<Column<'_>> {
        let Self::Object(object) = self else {
            return None;
        };
        let group = object.comparison_group()?;
        group.uniform().then(|| {
            Column::new(Values::Struct {
                fields: group.columns(object.rows()),
                len: object.rows(),
            })
        })
    }
}
