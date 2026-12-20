//! Publication compares a list as one value. A mismatch replaces the
//! entire list, even when only one nested field changed. Compare through
//! the original spans and masks so the winning leaf still owns its exact
//! numeric forms, key ranks, receiver identities and selections.
use super::{resolve, Census, Column, Leaf, Scalar, Values, Variable};
use crate::compiled::leaf::records::nested::{Group, Source};
use crate::compiled::leaf::{Bits, Field, Records};
use crate::compiled::merge;
use ahash::HashMap;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;

// Descriptors are borrowed for one field merge. These keys identify
// immutable directories (including slice lengths), never array handles,
// row values or a layout surviving into the next invocation.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Directory<'s, 'a> {
    Flat(*const [Field<'a>]),
    Nested(*const Group<'a>),
    Native(*const [(&'s str, Column<'s>)]),
}

#[derive(Clone, Copy)]
enum Members<'s, 'a> {
    Flat(&'s [Field<'a>]),
    Nested(&'s Group<'a>),
    Native(&'s [(&'s str, Column<'s>)]),
}

impl<'s, 'a> Members<'s, 'a> {
    fn directory(self) -> Directory<'s, 'a> {
        match self {
            Self::Flat(fields) => Directory::Flat(fields),
            Self::Nested(group) => Directory::Nested(group),
            Self::Native(fields) => Directory::Native(fields),
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Flat(fields) => fields.len(),
            Self::Nested(group) => group.slots.len(),
            Self::Native(fields) => fields.len(),
        }
    }

    fn name(self, index: usize) -> &'s str {
        match self {
            Self::Flat(fields) => fields[index].0.as_str(),
            Self::Nested(group) => &group.members[group.slots[index].0].name,
            Self::Native(fields) => fields[index].0,
        }
    }

    // A decoded map keeps the last present occurrence of a literal
    // key. A visible dictionary entry can itself decode to null.
    fn live(self, slots: &[usize], row: usize) -> Option<usize> {
        slots.iter().rev().copied().find(|&slot| match self {
            Self::Flat(fields) => Bits::get(&fields[slot].2, row),
            Self::Nested(group) => Bits::get(&group.slots[slot].1, row),
            Self::Native(fields) => fields[slot].1.valid(row),
        })
    }

    fn read(self, slot: usize, row: usize) -> Value<'s, 'a> {
        match self {
            Self::Flat(fields) => Value::leaf(&fields[slot].1, row),
            Self::Nested(group) => match &group.members[group.slots[slot].0].source {
                Source::Field(leaf) => Value::leaf(leaf, row),
                Source::Children(children) => Value::Object(Self::Nested(children), row),
            },
            Self::Native(fields) => Value::column(fields[slot].1, row),
        }
    }
}

enum Items<'s, 'a> {
    Packed(&'s Records<'a>),
    Column(Column<'s>),
    Leaf(&'s Leaf<'a>),
}

impl<'s, 'a> Items<'s, 'a> {
    fn get(&self, row: usize) -> Value<'s, 'a> {
        match *self {
            Self::Column(column) => Value::column(column, row),
            Self::Leaf(leaf) => Value::leaf(leaf, row),
            Self::Packed(records) => {
                if records
                    .nulled
                    .as_ref()
                    .is_some_and(|mask| Bits::get(mask, row))
                {
                    return Value::Scalar(Scalar::Null);
                }
                let fields = match records.nested() {
                    Some(group) => Members::Nested(group),
                    None => Members::Flat(records.ordered_fields()),
                };
                Value::Object(fields, row)
            }
        }
    }
}

enum Value<'s, 'a> {
    Scalar(Scalar<'s>),
    List(Items<'s, 'a>, Range<usize>),
    Object(Members<'s, 'a>, usize),
    // Any stores existing handles. Date conversions and overlapping
    // object writes need an owned value at the selected coordinate.
    Stored(Cow<'s, Variable>),
}

impl<'s, 'a> Value<'s, 'a> {
    fn leaf(leaf: &'s Leaf<'a>, row: usize) -> Self {
        let logical = row;
        let Some((base, row)) = leaf.origin(row) else {
            return Self::Scalar(Scalar::Null);
        };
        match base {
            Leaf::Records(records) => match records.range(row) {
                Some((a, b)) => Self::List(Items::Packed(records), a..b),
                None => Self::Scalar(Scalar::Null),
            },
            Leaf::List(list) => {
                if let Some(value) = leaf.lent_row(logical) {
                    return Self::Stored(Cow::Owned(value));
                }
                match list.range(row) {
                    Some((a, b)) => Self::List(Items::Leaf(&list.child), a..b),
                    None => Self::Scalar(Scalar::Null),
                }
            }
            // An outer occurrence can own a reconstructed member array.
            // A bare directory would lose that path (including when a
            // gather must hide a loan through the original member).
            Leaf::Object(object) if !leaf.same(base) && object.plain_lists() => {
                Self::Stored(Cow::Owned(leaf.materialize(logical)))
            }
            Leaf::Object(object) => match object.comparison_group() {
                Some(group) => Self::Object(Members::Nested(group), row),
                None => Self::Stored(Cow::Owned(object.materialize(row))),
            },
            Leaf::Dated(_) => Self::Stored(Cow::Owned(leaf.materialize(logical))),
            Leaf::Input(input) => Self::column(input.column, row),
            Leaf::Typed(array) => Self::column(array.column(), row),
            Leaf::Joined(join) => Self::column(join.array().column(), row),
            Leaf::Any(values) => Self::stored(values.get(row)),
            _ => unreachable!("origin peels selections"),
        }
    }

    fn stored(value: Option<&'s Variable>) -> Self {
        match value {
            Some(value) => Self::Stored(Cow::Borrowed(value)),
            None => Self::Scalar(Scalar::Null),
        }
    }

    fn column(column: Column<'s>, row: usize) -> Self {
        let Some((column, row)) = resolve(column, row) else {
            return Self::Scalar(Scalar::Null);
        };
        match column.values {
            Values::Any(values) => Self::stored(values.get(row)),
            Values::List { child, .. } => {
                let (a, b) = column.list_range(row).expect("valid list");
                Self::List(Items::Column(child.column()), a..b)
            }
            Values::Struct { fields, .. } => Self::Object(Members::Native(fields), row),
            Values::Date(_) => Self::Stored(Cow::Owned(column.variable(row))),
            _ => Self::Scalar(Scalar::column(column, row).expect("resolved scalar")),
        }
    }
}

// The two sequences for a key can both contain multiple ranks. The
// layout decides which ranks to inspect, the row decides which is live.
#[derive(Default)]
struct Pair {
    left: SmallVec<[usize; 1]>,
    right: SmallVec<[usize; 1]>,
}

type Layouts<'s, 'a> = (Directory<'s, 'a>, Option<Directory<'s, 'a>>);

#[derive(Default)]
pub(crate) struct ListComparison<'s, 'a> {
    // Work is created for every sparse field, including scalar merges.
    // Initialize each directory only on its first structural comparison.
    plans: Option<HashMap<Layouts<'s, 'a>, Rc<[Pair]>>>,
    aligned: Option<HashMap<(*const Records<'a>, *const Records<'a>), bool>>,
    items: usize,
    fields: usize,
}

impl<'s, 'a> ListComparison<'s, 'a> {
    pub(crate) fn flush(self) {
        for (name, count) in [
            (
                "list comparison layouts",
                self.plans.as_ref().map_or(0, |plans| plans.len()),
            ),
            (
                "list comparison alignments",
                self.aligned.as_ref().map_or(0, |plans| plans.len()),
            ),
            ("list comparison items", self.items),
            ("record comparison fields", self.fields),
        ] {
            if count != 0 {
                Census::domain(name, count, 0);
            }
        }
    }

    // The publisher has checked that at least one side is a list.
    pub(crate) fn equal(&mut self, left: &'s Leaf<'a>, right: &'s Leaf<'a>, row: usize) -> bool {
        self.same(Value::leaf(left, row), Value::leaf(right, row))
    }

    // A mapped patch has already merged each item. Equality here decides
    // which original receivers survive, independently of list equality.
    pub(crate) fn matches_item(
        &mut self,
        records: &'s Records<'a>,
        item: usize,
        prior: &Variable,
    ) -> bool {
        self.items += 1;
        self.matches(Items::Packed(records).get(item), prior)
    }

    fn bind(&mut self, left: Members<'s, 'a>, right: Option<Members<'s, 'a>>) -> Rc<[Pair]> {
        let key = (left.directory(), right.map(Members::directory));
        self.plans
            .get_or_insert_with(HashMap::default)
            .entry(key)
            .or_insert_with(|| {
                let mut slots = HashMap::default();
                let mut pairs = Vec::<Pair>::with_capacity(left.len());
                for (side, fields) in [Some(left), right].into_iter().flatten().enumerate() {
                    for slot in 0..fields.len() {
                        let index = *slots.entry(fields.name(slot)).or_insert_with(|| {
                            pairs.push(Pair::default());
                            pairs.len() - 1
                        });
                        if side == 0 {
                            pairs[index].left.push(slot);
                        } else {
                            pairs[index].right.push(slot);
                        }
                    }
                }
                pairs.into()
            })
            .clone()
    }

    // A pair of independent, aligned flat records needs no slot table.
    // An opaque field only changes the comparison of that one field.
    fn aligned(
        &mut self,
        left: &'s Records<'a>,
        x: Range<usize>,
        right: &'s Records<'a>,
        y: Range<usize>,
    ) -> bool {
        x.zip(y).all(|(i, j)| {
            self.items += 1;
            let a = left.nulled.as_ref().is_some_and(|mask| Bits::get(mask, i));
            let b = right.nulled.as_ref().is_some_and(|mask| Bits::get(mask, j));
            if a || b {
                return a == b;
            }
            left.fields
                .iter()
                .zip(&right.fields)
                .all(|((_, l, p), (_, r, q))| {
                    self.fields += 1;
                    match (Bits::get(p, i), Bits::get(q, j)) {
                        (false, false) => true,
                        (true, true) => l
                            .scalar_equal(i, r, j)
                            .unwrap_or_else(|| self.same(Value::leaf(l, i), Value::leaf(r, j))),
                        _ => false,
                    }
                })
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn same(&mut self, left: Value<'s, 'a>, right: Value<'s, 'a>) -> bool {
        match (left, right) {
            (Value::Scalar(a), Value::Scalar(b)) => a == b,
            (Value::Stored(value), cell) | (cell, Value::Stored(value)) => {
                self.matches(cell, value.as_ref())
            }
            (Value::List(a, x), Value::List(b, y)) => {
                if x.len() != y.len() || x.is_empty() {
                    return x.len() == y.len();
                }
                if let (&Items::Packed(l), &Items::Packed(r)) = (&a, &b) {
                    if *self
                        .aligned
                        .get_or_insert_with(HashMap::default)
                        .entry((l, r))
                        .or_insert_with(|| {
                            l.independent()
                                && r.independent()
                                && l.fields
                                    .iter()
                                    .map(|f| &f.0)
                                    .eq(r.fields.iter().map(|f| &f.0))
                        })
                    {
                        return self.aligned(l, x, r, y);
                    }
                }
                x.zip(y).all(|(i, j)| {
                    self.items += 1;
                    self.same(a.get(i), b.get(j))
                })
            }
            (Value::Object(a, i), Value::Object(b, j)) => {
                self.bind(a, Some(b)).iter().all(|pair| {
                    self.fields += 1;
                    match (a.live(&pair.left, i), b.live(&pair.right, j)) {
                        (None, None) => true,
                        (Some(l), Some(r)) => self.same(a.read(l, i), b.read(r, j)),
                        _ => false,
                    }
                })
            }
            _ => false,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn matches(&mut self, cell: Value<'s, 'a>, value: &Variable) -> bool {
        match (cell, value) {
            (Value::Stored(v), _) => merge::equal(v.as_ref(), value),
            (Value::Scalar(v), _) => Scalar::variable(Some(value)).is_some_and(|u| u == v),
            (Value::List(items, span), Variable::Array(array)) => {
                let values = array.borrow();
                span.len() == values.len()
                    && span.zip(values.iter()).all(|(i, value)| {
                        self.items += 1;
                        self.matches(items.get(i), value)
                    })
            }
            (Value::Object(fields, row), Variable::Object(object)) => {
                let map = object.borrow();
                let mut count = 0;
                // Appended paths are likely to disprove equality. Probe
                // their literal keys before touching a deferred payload.
                for pair in self.bind(fields, None).iter().rev() {
                    self.fields += 1;
                    if let Some(slot) = fields.live(&pair.left, row) {
                        let Some(other) = merge::member(&map, fields.name(slot)) else {
                            return false;
                        };
                        if !self.matches(fields.read(slot, row), other) {
                            return false;
                        }
                        count += 1;
                    }
                }
                count == merge::visible_len(&map)
            }
            _ => false,
        }
    }
}
