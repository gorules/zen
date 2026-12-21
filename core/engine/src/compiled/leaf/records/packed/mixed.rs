//! Mixed list items share one structural directory. Capturing items can
//! add several live pieces in any order, with handles that change between calls.
//! Bind only the former by layout and project both in the same item order.
use super::{Directory, Keys, ListParents, ListView, PackedList};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Leaf, List};
use crate::compiled::runtime::{Key, LayoutSite, ObjectSlot};
use ahash::HashMap;
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use zen_expression::lane::{PackedAccess, PackedRead, Projected, Projection};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::variable::ShapeHint;

#[derive(Debug)]
pub(crate) struct MixedPlan {
    access: PackedAccess,
    fields: Box<[(Key, Key)]>,
    paths: Box<[(u32, usize)]>,
    site: LayoutSite<Option<Rc<Bindings>>>,
    source: LayoutSite<Option<(usize, Rc<Bindings>)>>,
}

#[derive(Debug)]
struct Bindings {
    slots: Box<[ObjectSlot]>,
    // Each hint belongs to just one literal name. VariableMap checks
    // the current shape ID, including on a miss or after key removal.
    hints: RefCell<Box<[ShapeHint]>>,
}

impl MixedPlan {
    pub(crate) fn link(read: &PackedRead) -> Option<Self> {
        if read.item_keys()
            || read.fields().is_empty()
            || !matches!(
                read.access(),
                PackedAccess::Fields | PackedAccess::Forward(_)
            )
        {
            return None;
        }
        let fields = read
            .fields()
            .iter()
            .map(|name| {
                let physical = match DotPath::escape(name) {
                    Cow::Borrowed(_) => name.clone(),
                    Cow::Owned(path) => path.into(),
                };
                (name.clone(), physical)
            })
            .collect();
        // Lane links a sorted directory of immediate fields. A dynamic
        // cell can itself be an object. Leave its suffix in Lane.
        let paths = read
            .paths()
            .iter()
            .map(|path| {
                let slot = read
                    .fields()
                    .binary_search(&path.keys[0])
                    .expect("item field");
                (path.site, slot)
            })
            .collect();
        Some(Self {
            access: read.access(),
            fields,
            paths,
            site: LayoutSite::default(),
            source: LayoutSite::default(),
        })
    }

    pub(crate) fn project<'s, 'a>(
        &'s self,
        list: &'s List<'a>,
        source: &'s Leaf<'a>,
        selected: Option<&'s [usize]>,
    ) -> Option<PackedList<'s, 'a>> {
        let Leaf::Stitched(parts) = &list.child else {
            return None;
        };
        // A previously lent array or structural item can now differ
        // from the original offsets or fields, even at a missing key.
        if source.has_lent_list() {
            return None;
        }
        let (pieces, located) = parts.parts();
        let bound = list.projected.bind(&self.source, || {
            let mut structural = None;
            for (piece, source) in pieces.iter().enumerate() {
                match source {
                    Leaf::Object(record) if structural.is_none() => {
                        structural = Some((piece, record));
                    }
                    Leaf::Any(_) => {}
                    _ => return None,
                }
            }
            let (piece, record) = structural?;
            let named = self.site.for_object(record, || {
                Census::domain("packed projection bound", self.fields.len(), 0);
                let slots = self
                    .fields
                    .iter()
                    .map(|(_, path)| record.projected_slot(path))
                    .collect::<Option<Box<[_]>>>()?;
                Some(Rc::new(Bindings {
                    slots,
                    hints: RefCell::new(vec![ShapeHint::default(); self.fields.len()].into()),
                }))
            });
            // Identical names can describe different storage. A synthetic
            // receiver requires ordinary alias handling. Check that once
            // per immutable source, including for a stitched member.
            let bindings = named.as_ref()?;
            Census::domain("list projected storage checked", bindings.slots.len(), 0);
            bindings
                .slots
                .iter()
                .all(|&slot| match slot {
                    ObjectSlot::Missing => true,
                    ObjectSlot::Stored(i) => !record.field_at(i).reconstructs(true),
                })
                .then(|| (piece, bindings.clone()))
        });
        let &(structural, ref bindings) = bound.as_ref()?;
        let Leaf::Object(record) = &pieces[structural] else {
            unreachable!("bound structural directory")
        };
        let fields: SmallVec<[_; 4]> = bindings
            .slots
            .iter()
            .map(|&slot| match slot {
                ObjectSlot::Missing => None,
                ObjectSlot::Stored(i) => Some(record.field_at(i)),
            })
            .collect();
        let (parents, spans) = ListParents::project(list, source, selected)?;
        let children = *parents.offsets.last()? as usize;
        let mut columns: Vec<_> = fields
            .iter()
            .map(|_| ColumnBuilder::with_capacity(children))
            .collect();
        let mut reads = 0;
        for span in spans {
            for (piece, at) in located.span(span)? {
                if piece == structural {
                    // Resolve selections and masks at this cell. Opening
                    // a source column can gather all its unrelated rows.
                    for (&field, column) in fields.iter().zip(&mut columns) {
                        match field.and_then(|field| field.origin(at)) {
                            None => column.push_null(),
                            Some((Leaf::Input(input), row)) => column.push_cell(&input.column, row),
                            Some((Leaf::Typed(array), row)) => {
                                column.push_cell(&array.column(), row)
                            }
                            Some((base, row)) => column.push_variable(base.materialize(row)),
                        }
                    }
                } else {
                    let Leaf::Any(live) = &pieces[piece] else {
                        unreachable!("bound stored items")
                    };
                    // Lane literal member reads on a null or other
                    // non-object item produce null for every key.
                    let Some(Variable::Object(handle)) = live.get(at) else {
                        for column in &mut columns {
                            column.push_null();
                        }
                        continue;
                    };
                    let object = handle.borrow();
                    let mut hints = bindings.hints.borrow_mut();
                    for (((name, _), hint), column) in
                        self.fields.iter().zip(hints.iter_mut()).zip(&mut columns)
                    {
                        reads += 1;
                        match object.get_hinted(hint, name) {
                            Some(value) => column.push_variable(value.clone()),
                            None => column.push_null(),
                        }
                    }
                }
            }
        }
        Census::domain("list receiver fields read", reads, size_of::<Variable>());
        Census::domain("list item fields projected", fields.len(), 0);
        Census::domain(
            "list projected item cells",
            children.saturating_mul(fields.len()),
            0,
        );
        let fields = self
            .fields
            .iter()
            .zip(columns)
            .map(|((name, _), column)| (name.as_ref(), column.finish()))
            .collect();
        Some(PackedList {
            exposure: self.access,
            parents,
            directory: Directory::Mixed(Columns {
                fields,
                children,
                paths: &self.paths,
            }),
        })
    }
}

pub(super) struct Columns<'s> {
    fields: Vec<(&'s str, Array)>,
    children: usize,
    paths: &'s [(u32, usize)],
}

impl Columns<'_> {
    pub(super) fn domain(&self) -> ListView<'_> {
        Census::domain("packed Lane fields", self.fields.len(), 0);
        ListView {
            fields: self
                .fields
                .iter()
                .map(|(name, array)| (*name, array.column()))
                .collect(),
            children: self.children,
            items: None,
        }
    }

    pub(super) fn projection(&self, site: u32) -> Option<Projection<'_>> {
        let at = self.paths.binary_search_by_key(&site, |&(s, _)| s).ok()?;
        let (_, slot) = self.paths[at];
        Census::domain("packed projected column", 1, 0);
        Some(Projection {
            fields: 1,
            read: Projected::Column(self.fields[slot].1.column()),
        })
    }
}

type Spans = SmallVec<[Range<usize>; 2]>;

impl<'s> ListParents<'s> {
    fn project(
        list: &'s List<'_>,
        source: &Leaf<'_>,
        selected: Option<&'s [usize]>,
    ) -> Option<(Self, Spans)> {
        let mut spans = Spans::new();
        let direct = matches!(source, Leaf::List(_));
        if direct
            && selected.is_none()
            && list.offsets.first() == Some(&0)
            && Bits::full(list.parents.spans(), 0, source.len())
        {
            spans.push(0..*list.offsets.last()? as usize);
            return Some((
                Self {
                    offsets: Cow::Borrowed(&list.offsets),
                    validity: None,
                    selected_mask: None,
                    keys: None,
                },
                spans,
            ));
        }

        // Offsets index unique active parents. Lane still addresses the
        // dictionary by its original row, including repeats and holes.
        let count = selected.map_or(source.len(), <[usize]>::len);
        let repeated =
            count > 1 && (!direct || selected.is_some_and(|rows| !rows.is_sorted_by(|a, b| a < b)));
        let mut offsets = Vec::with_capacity(count + 1);
        offsets.push(0i32);
        let mut dense = HashMap::default();
        let visit = |row| -> Option<i32> {
            let Some((_, at)) = source.origin(row) else {
                return Some(-1);
            };
            let Some((start, end)) = list.range(at) else {
                return Some(-1);
            };
            let key = i32::try_from(spans.len()).ok()?;
            if repeated {
                let prior = *dense.entry(at).or_insert(key);
                if prior != key {
                    return Some(prior);
                }
            }
            let next = offsets
                .last()?
                .checked_add(i32::try_from(end.checked_sub(start)?).ok()?)?;
            spans.push(start..end);
            offsets.push(next);
            Some(key)
        };
        let keys = match selected {
            Some(rows) => Keys::Selected(Selected::bind(source.len(), rows, visit)?),
            None => Keys::Owned((0..source.len()).map(visit).collect::<Option<Vec<_>>>()?),
        };
        let parents = Self {
            offsets: Cow::Owned(offsets),
            // All invalid or masked parents already have a missing key.
            validity: None,
            selected_mask: None,
            keys: Some(keys),
        };
        Some((parents, spans))
    }
}

// A sparse Lane subset can address high original parent ordinals. Keep
// initialized index storage between issues, clearing just reached entries.
// No values or references to an input survive the invocation.
pub(super) struct Selected<'s> {
    keys: Vec<i32>,
    len: usize,
    rows: &'s [usize],
}

impl<'s> Selected<'s> {
    thread_local! {
        static POOL: RefCell<Vec<Vec<i32>>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn bind(
        len: usize,
        rows: &'s [usize],
        mut visit: impl FnMut(usize) -> Option<i32>,
    ) -> Option<Self> {
        let mut keys = Self::POOL.with_borrow_mut(Vec::pop).unwrap_or_default();
        if len > keys.len() {
            Census::domain(
                "list parent keys initialized",
                len - keys.len(),
                size_of::<i32>(),
            );
            keys.resize(len, -1);
        }
        Census::domain("list parent keys selected", rows.len(), 0);
        let mut selected = Self { keys, len, rows };
        for &row in rows {
            if row < len && selected.keys[row] < 0 {
                selected.keys[row] = visit(row)?;
            }
        }
        Some(selected)
    }

    pub(super) fn slice(&self) -> &[i32] {
        &self.keys[..self.len]
    }
}

impl Drop for Selected<'_> {
    fn drop(&mut self) {
        Selected::POOL.with_borrow_mut(|pool| {
            // Bound the retained bytes across all concurrently bound
            // list operands. A large one-off request retires its buffer.
            const MAX_KEYS: usize = 1_048_576 / size_of::<i32>();
            if pool.len() < 32
                && self.keys.capacity() + pool.iter().map(Vec::capacity).sum::<usize>() <= MAX_KEYS
            {
                for &row in self.rows {
                    if row < self.len {
                        self.keys[row] = -1;
                    }
                }
                pool.push(std::mem::take(&mut self.keys));
            }
        });
    }
}
