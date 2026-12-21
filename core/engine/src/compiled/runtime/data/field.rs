//! A merge retains earlier representations of equal values and the ranks
//! of occupied fields. The two are separate from parent row validity.
use super::*;
use crate::compiled::census::Census;
use crate::compiled::leaf::ListComparison;
use crate::compiled::merge;
use crate::compiled::runtime::Domain;
use rust_decimal::Decimal;
use std::borrow::Cow;
use zen_expression::lane::Scaled;

pub(in crate::compiled::runtime) struct MergeResult<'a> {
    pub value: Leaf<'a>,
    // Only newly occupied and deleted rows change order. A fresh column
    // can supply its own presence mask without storing a second copy.
    ranks: Ranks,
}

enum Ranks {
    Fresh,
    Same,
    Changed { added: Vec<u64>, removed: Vec<u64> },
}

impl<'a> MergeResult<'a> {
    pub fn fresh(value: Leaf<'a>) -> Self {
        Self {
            value,
            ranks: Ranks::Fresh,
        }
    }

    fn unchanged(value: &Leaf<'a>) -> Self {
        Self {
            value: value.clone(),
            ranks: Ranks::Same,
        }
    }

    pub(super) fn same_positions(&self) -> bool {
        matches!(self.ranks, Ranks::Same)
    }

    pub fn update(
        self,
        positions: &mut super::super::observation::Positions,
    ) -> (Leaf<'a>, Option<Vec<u64>>) {
        let added = match self.ranks {
            Ranks::Fresh => Some(
                self.value
                    .presence(self.value.len())
                    .unwrap_or_else(|| Bits::ones(self.value.len())),
            ),
            Ranks::Same => None,
            Ranks::Changed { added, removed } => {
                if !Bits::none(&removed) {
                    positions.retain_mut(|(_, mask)| {
                        if mask.iter().zip(&removed).any(|(m, r)| m & r != 0) {
                            for (m, r) in Rc::make_mut(mask).iter_mut().zip(&removed) {
                                *m &= !*r;
                            }
                            return !Bits::none(mask);
                        }
                        true
                    });
                }
                (!Bits::none(&added)).then_some(added)
            }
        };
        (self.value, added)
    }
}

enum Collision {
    Previous,
    Incoming,
    Object(Variable),
}

// A direct, occupied numeric column has neither absent rows nor deletes.
// A gathered or masked column cannot supply that proof through a cached
// dense projection. Check physical coverage, including both scale buffers.
#[derive(Clone, Copy)]
enum Numbers<'s> {
    Scaled(&'s [i64], &'s [u8]),
    Integers(&'s [i64]),
    Decimals(&'s [Decimal]),
}

impl<'s> Numbers<'s> {
    fn direct(leaf: &'s Leaf<'_>, rows: usize) -> Option<Values<'s>> {
        if !matches!(leaf, Leaf::Typed(_) | Leaf::Input(_) | Leaf::Any(_)) || leaf.len() != rows {
            return None;
        }
        let column = leaf.native_storage()?;
        if let Some((bits, offset)) = column.validity {
            // A native caller can supply an all-present window of a
            // nullable column. Prove this invocation's range, including
            // its bit offset. An explicit-null sentinel is not a window.
            if offset == usize::MAX
                || offset.checked_add(rows).is_none()
                || !Bits::full(bits, offset, rows)
            {
                return None;
            }
        }
        Some(column.values)
    }

    fn bind(values: Values<'s>, rows: usize) -> Option<Self> {
        Some(match values {
            Values::Scaled { mant, scale } => Self::Scaled(mant.get(..rows)?, scale.get(..rows)?),
            Values::I64(v) => Self::Integers(v.get(..rows)?),
            Values::Dec(v) => Self::Decimals(v.get(..rows)?),
            _ => return None,
        })
    }

    fn get(self, row: usize) -> Decimal {
        match self {
            Self::Scaled(m, s) => Scaled::decimal(m[row], s[row]),
            Self::Integers(v) => Decimal::from(v[row]),
            Self::Decimals(v) => v[row],
        }
    }
}

impl<'a> MergeResult<'a> {
    fn numeric(old: &Leaf<'a>, patch: &Leaf<'a>, changed: Option<&mut [u64]>) -> Option<Self> {
        let rows = patch.len();
        let next = Numbers::bind(Numbers::direct(patch, rows)?, rows)?;
        let previous = Numbers::direct(old, rows)?;
        if let Values::Any(values) = previous {
            // Only an actual Number can equal a number. Never open a
            // previous array or object to prove this type mismatch.
            let values = values.get(..rows)?;
            Census::domain("field dense dynamic comparisons", rows, 0);
            return Some(Self::dense(
                old,
                patch,
                changed,
                |i| !matches!(&values[i], Variable::Number(n) if *n == next.get(i)),
            ));
        }
        let prior = Numbers::bind(previous, rows)?;
        Census::domain("field dense numeric comparisons", rows, 0);
        Some(match (prior, next) {
            (Numbers::Scaled(a, sa), Numbers::Scaled(b, sb)) => {
                Self::dense(old, patch, changed, |i| {
                    // Overscale raw values can truncate to the same decimal.
                    if sa[i] == sb[i] && u32::from(sa[i]) <= Decimal::MAX_SCALE {
                        a[i] != b[i]
                    } else {
                        Scaled::decimal(a[i], sa[i]) != Scaled::decimal(b[i], sb[i])
                    }
                })
            }
            _ => Self::dense(old, patch, changed, |i| prior.get(i) != next.get(i)),
        })
    }

    // Accumulate exact receiver changes in place. Only mixed winners
    // need routing. The uniform prefix can be recovered from a single bit.
    fn dense(
        old: &Leaf<'a>,
        patch: &Leaf<'a>,
        mut changed: Option<&mut [u64]>,
        differs: impl Fn(usize) -> bool,
    ) -> Self {
        let rows = patch.len();
        let mut positions = Vec::new();
        let (mut incoming, mut keep) = (false, false);
        for word in 0..rows.div_ceil(64) {
            let base = word * 64;
            let width = (rows - base).min(64);
            let mut delta = 0;
            for bit in 0..width {
                delta |= u64::from(differs(base + bit)) << bit;
            }
            if let Some(bits) = changed.as_deref_mut() {
                bits[word] |= delta;
            }
            let prefix = incoming;
            incoming |= delta != 0;
            keep |= delta.count_ones() as usize != width;
            if incoming && keep {
                if positions.is_empty() {
                    Census::domain("field routed rows", rows, size_of::<(usize, usize)>());
                    positions.reserve_exact(rows);
                    positions.extend((0..base).map(|r| (usize::from(prefix), r)));
                }
                positions.extend((0..width).map(|i| (((delta >> i) & 1) as usize, base + i)));
            }
        }
        if changed.is_some() {
            Census::domain("field dense change words", rows.div_ceil(64), 0);
        }
        let value = if !incoming {
            old.clone()
        } else if !keep {
            patch.clone()
        } else {
            Leaf::stitched(vec![old.clone(), patch.clone()], positions.into())
        };
        Self {
            value,
            ranks: Ranks::Same,
        }
    }
}

// Complete decompositions live only from the dense read to its patch.
// The original leaf, not the shape or field name, identifies the rows.
pub(in crate::compiled::runtime) struct Opened<'a> {
    source: Leaf<'a>,
    members: Leaf<'a>,
}

impl<'a> Opened<'a> {
    pub(in crate::compiled::runtime) fn new(source: Leaf<'a>, members: Leaf<'a>) -> Self {
        Self { source, members }
    }
}

// Coordinates in the parent field and the corresponding compact record.
// Only rows with a real change can take the new shell. The others must
// continue to resolve to the original receiver, including later writes.
struct RecordMerge<'a> {
    checked: Vec<u64>,
    changed: Vec<u64>,
    selected: Option<Rc<[usize]>>,
    value: Leaf<'a>,
}

impl<'a> RecordMerge<'a> {
    fn source<'s>(mut leaf: &'s Leaf<'a>) -> &'s Leaf<'a> {
        loop {
            leaf = match leaf {
                Leaf::Masked(mask) => mask.parts().0,
                Leaf::Picked(pick) => pick.parts().0,
                _ => return leaf,
            };
        }
    }

    // Presence has already been intersected in the parent coordinates.
    // Keep the column order and ranks of a selected structural source.
    fn fields<'s>(leaf: &'s Leaf<'a>, selected: Option<&Rc<[usize]>>) -> Option<Cow<'s, Data<'a>>> {
        let (source, pick, occurrences) = leaf.selected_source(selected, |_, _, _| {});
        let Leaf::Object(object) = source else {
            return None;
        };
        let data = object.independent_fields()?;
        Some(match pick {
            Some(at) => Cow::Owned(data.select_as(&at, &occurrences)),
            None => Cow::Borrowed(data),
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn bind(
        old: &Leaf<'a>,
        patch: &Leaf<'a>,
        previous: Option<&[u64]>,
        take: &[u64],
        opened: &[Opened<'a>],
    ) -> Option<Self> {
        let rows = patch.len();
        let mut checked = take.to_vec();
        if let Some(previous) = previous {
            Bits::and(&mut checked, previous);
        }
        if Bits::none(&checked) {
            return None;
        }
        let bound = opened.iter().find(|read| read.source.same(old));
        let receiver = bound.map_or(old, |read| &read.members);
        let source = Self::source(receiver);
        let native = matches!(source, Leaf::Input(input)
            if matches!(input.column.values, Values::Struct { .. }));
        let stored = if native || matches!(source, Leaf::Object(_)) {
            None
        } else {
            Some(Domain::receiver_fields(old, &mut checked)?)
        };
        let selected: Option<Rc<[usize]>> =
            (!Bits::full(&checked, 0, rows)).then(|| Bits::rows(&checked).collect());
        let base = match stored {
            Some(fields) => fields,
            None if native => Data::native_record(old, "", None, selected.as_ref())?,
            // A retained structural result can have denser storage than
            // its insertion ranks. Compare only actually occupied keys.
            None => Self::fields(receiver, selected.as_ref())?
                .into_owned()
                .writes(),
        };
        if base.nulls.is_some() {
            return None;
        }
        let incoming = Self::fields(patch, selected.as_ref())?;
        if bound.is_some() {
            Census::domain("member receiver merges reused", base.rows, 0);
        }
        let mut changed = vec![0; base.rows.div_ceil(64)];
        Census::domain("structural object merges", base.rows, 0);
        let result = base.combine_fields(&incoming, Some(&mut changed), &[]);
        if cfg!(test) || Census::on() {
            let updates = changed.iter().map(|word| word.count_ones() as usize).sum();
            Census::domain("structural object changes", updates, 0);
        }
        let changed = if let Some(at) = &selected {
            let mut mask = vec![0; checked.len()];
            for row in Bits::rows(&changed) {
                Bits::on(&mut mask, at[row]);
            }
            mask
        } else {
            changed
        };
        Some(Self {
            checked,
            changed,
            selected,
            value: Object::record(result),
        })
    }

    // A dotted list assignment can have both existing and new parents.
    // Only the old parents were compacted. Reuse their exact selection
    // if every row took the patch and the member itself came back intact.
    fn list_patch(&self, patch: &Leaf<'a>, old: &Leaf<'a>, take: &[u64]) -> Option<Leaf<'a>> {
        let at = self.selected.as_ref()?;
        let (Leaf::Object(full), Leaf::Object(compact)) = (patch, &self.value) else {
            return None;
        };
        let [(key, list @ Leaf::List(_))] = full.snapshot().fields.as_slice() else {
            return None;
        };
        let ObjectSlot::Stored(slot) = compact.projected_slot(key)? else {
            return None;
        };
        let Leaf::Picked(pick) = compact.field_at(slot) else {
            return None;
        };
        if !pick.returns_to(list, at) || old.plain_lists() || !Bits::full(take, 0, patch.len()) {
            return None;
        }
        Census::domain("joined list patch parents", at.len(), 0);
        Some(patch.patched_record(self.value.clone(), at.clone()))
    }
}

#[derive(Default)]
struct Work<'s, 'a> {
    lists: ListComparison<'s, 'a>,
    shared: usize,
    packed: usize,
    scalars: usize,
    fallback: usize,
}

impl<'s, 'a> Work<'s, 'a> {
    fn flush(self) {
        self.lists.flush();
        for (op, n) in [
            ("field shared cells", self.shared),
            ("field packed comparisons", self.packed),
            ("field scalar comparisons", self.scalars),
            ("field value comparisons", self.fallback),
        ] {
            if n != 0 {
                Census::domain(op, n, 0);
            }
        }
    }

    fn compare(&mut self, old: &'s Leaf<'a>, patch: &'s Leaf<'a>, row: usize) -> Collision {
        let equal = |same| {
            if same {
                Collision::Previous
            } else {
                Collision::Incoming
            }
        };
        // Both presences were checked before reaching the collision mask.
        // A native struct produces two distinct objects, even on repeated
        // loads. Distinct objects still delete matching null members.
        let (a, i) = old.origin(row).expect("present previous field");
        let (b, j) = patch.origin(row).expect("present incoming field");
        // Two gathers can own different edits of the same plain array.
        // A shared physical row alone cannot prove those values equal.
        if i == j
            && a.same(b)
            && !a.reconstructs_object()
            && !matches!(a, Leaf::Dated(_))
            && (!matches!(a, Leaf::List(_)) || old.same(patch))
        {
            self.shared += 1;
            return Collision::Previous;
        }
        if matches!(b, Leaf::Object(object) if object.independent_fields().is_some())
            && !matches!(a, Leaf::Dated(_))
            && !matches!(a.read().shape(i), Shape::Object | Shape::Other)
        {
            return Collision::Incoming;
        }
        if let Some(matches) = a.scalar_equal(i, b, j) {
            self.scalars += 1;
            return equal(matches);
        }
        // Inspect the physical kind, but read each value in the original
        // occurrence. A declaration can turn a raw value into an object,
        // which still needs the recursive object merge below.
        let list = |leaf: &Leaf<'_>, at| {
            !matches!(leaf, Leaf::Dated(_)) && matches!(leaf.read().shape(at), Shape::List(_))
        };
        if list(a, i) || list(b, j) {
            self.packed += 1;
            return equal(self.lists.equal(old, patch, row));
        }
        let left = old.materialize(row);
        self.fallback += 1;
        let right = patch.materialize(row);
        if left.is_object() && right.is_object() {
            let merged = left.merge_nested(&right);
            if let (Variable::Object(a), Variable::Object(b)) = (&left, &merged) {
                if Rc::ptr_eq(a, b) {
                    return Collision::Previous;
                }
            }
            return Collision::Object(merged);
        }
        equal(merge::equal(&left, &right))
    }
}

impl<'a> Data<'a> {
    // A dynamic result carries every row explicitly. A fresh field
    // only needs a mask once a real null is found.
    fn dynamic_mask(values: &[Variable]) -> Option<Mask> {
        Census::domain("dynamic field values inspected", values.len(), 0);
        let mut nulls = values
            .iter()
            .enumerate()
            .filter_map(|(i, value)| matches!(value, Variable::Null).then_some(i));
        let first = nulls.next()?;
        Census::domain("field merge masks", values.len(), 0);
        let mut present = Bits::ones(values.len());
        Bits::set(&mut present, first, false);
        for row in nulls {
            Bits::set(&mut present, row, false);
        }
        Some(present.into())
    }

    // An owned ending already holds its final column. Leave the handle
    // in place whenever deleting explicit nulls cannot change it.
    pub(in crate::compiled::runtime) fn end_field(value: &mut Leaf<'a>) {
        if let Leaf::Any(values) = value {
            if let Some(mask) = Self::dynamic_mask(values) {
                *value = Leaf::masked(value.clone(), &mask);
                return;
            }
        } else if !value.dense_values() {
            *value = Self::field(None, value);
            return;
        }
        Census::domain("ending field retained", value.len(), 0);
    }

    pub(in crate::compiled::runtime) fn field(
        old: Option<&Leaf<'a>>,
        patch: &Leaf<'a>,
    ) -> Leaf<'a> {
        if let (None, Leaf::Any(values)) = (old, patch) {
            let Some(mask) = Self::dynamic_mask(values) else {
                Census::domain("dense field transfer", values.len(), 0);
                return patch.clone();
            };
            return Leaf::masked(patch.clone(), &mask);
        }
        Self::merge_field(old, patch, None).value
    }

    // The first reached predecessor keeps explicit nulls. A subsequent
    // explicit null deletes, absence never writes. Iterate only on actual
    // collisions and build a row routing table only for mixed sources.
    pub(in crate::compiled::runtime) fn merge_field(
        old: Option<&Leaf<'a>>,
        patch: &Leaf<'a>,
        first: Option<&[u64]>,
    ) -> MergeResult<'a> {
        Self::merge_member(old, patch, first, None, &[])
    }

    pub(super) fn merge_member(
        old: Option<&Leaf<'a>>,
        patch: &Leaf<'a>,
        first: Option<&[u64]>,
        mut changed: Option<&mut [u64]>,
        opened: &[Opened<'a>],
    ) -> MergeResult<'a> {
        // A fresh destination drops explicit nulls only on the selected
        // rows. Keep a surrounding parent/rank mask in its own domain.
        // First-edge nulls and receiver deltas need the full merge below.
        if old.is_none() && first.is_none() && changed.is_none() {
            let (field, outer) = match patch {
                Leaf::Masked(mask) => {
                    let (inner, mask) = mask.parts();
                    (inner, Some(mask))
                }
                _ => (patch, None),
            };
            if let Leaf::Scattered(view) = field {
                let source = view.source();
                if source.len() == view.positions().len()
                    && (source.known_scalar() || source.stable_cells())
                    && !matches!(source, Leaf::Scattered(_) | Leaf::Masked(_))
                {
                    Census::domain("compact fresh field rows", source.len(), 0);
                    let compact = Self::field(None, source);
                    let value = if compact.same(source) {
                        patch.clone()
                    } else {
                        let value = view.with_field(compact);
                        match outer {
                            Some(mask) => Leaf::masked(value, mask),
                            None => value,
                        }
                    };
                    return MergeResult::fresh(value);
                }
            }
        }
        let rows = patch.len();
        let shared = old.is_some_and(|old| {
            old.same(patch)
                && (matches!(old, Leaf::Records(_) | Leaf::List(_))
                    || old.stable_cells()
                    || old.scalar())
        });
        if (old.is_none() || shared) && patch.dense_values() {
            Census::domain("dense field transfer", rows, 0);
            return if shared {
                MergeResult::unchanged(patch)
            } else {
                if let Some(changed) = changed {
                    changed.fill(u64::MAX);
                    Bits::trim(changed, rows);
                }
                MergeResult::fresh(patch.clone())
            };
        }
        // Equal representations allow a transfer, but do not prove a
        // change to an enclosing stored receiver.
        if changed.is_none() && old.is_some_and(|old| patch.replaces_dense(old)) {
            Census::domain("same representation transfer", rows, 0);
            return MergeResult {
                value: patch.clone(),
                ranks: Ranks::Same,
            };
        }
        if let Some(old) = old {
            if let Some(result) = MergeResult::numeric(old, patch, changed.as_deref_mut()) {
                return result;
            }
        }
        Census::domain("field merge masks", rows, 0);
        let written = patch.presence(rows);
        if let Some(old) = old {
            if written.as_ref().is_some_and(|bits| Bits::none(bits)) {
                return MergeResult::unchanged(old);
            }
        }
        let mut take = patch.valued(rows);
        if let Some(first) = first {
            Bits::or(&mut take, first);
        }
        if let Some(bits) = &written {
            Bits::and(&mut take, bits);
        }
        let Some(old) = old else {
            if let Some(changed) = changed {
                Bits::or(changed, &take);
            }
            let value = if written.as_ref() == Some(&take) {
                patch.clone()
            } else {
                masked(patch.clone(), take)
            };
            return MergeResult::fresh(value);
        };
        debug_assert_eq!(old.len(), rows);
        let previous = old.presence(rows);
        let records = if matches!(RecordMerge::source(patch), Leaf::Object(_)) {
            RecordMerge::bind(old, patch, previous.as_deref(), &take, opened)
        } else {
            None
        };
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut changes = Vec::new();
        let mut keep = false;
        let mut work = Work::default();
        for (word, incoming) in take.iter_mut().enumerate() {
            let mut was = previous.as_ref().map_or(u64::MAX, |bits| bits[word]);
            if word == rows / 64 {
                was &= (1u64 << (rows % 64)) - 1;
            }
            let writes = written.as_ref().map_or(u64::MAX, |bits| bits[word]);
            let new = *incoming & !was;
            let deleted = was & writes & !*incoming;
            if new != 0 {
                if added.is_empty() {
                    added.resize(rows.div_ceil(64), 0);
                }
                added[word] = new;
            }
            if deleted != 0 {
                if removed.is_empty() {
                    removed.resize(rows.div_ceil(64), 0);
                }
                removed[word] = deleted;
            }
            keep |= was & !writes != 0;
            let mut conflicts = was & *incoming;
            if shared {
                *incoming &= !conflicts;
                continue;
            }
            if let Some(records) = &records {
                let checked = records.checked[word];
                let equal = checked & !records.changed[word];
                keep |= equal != 0;
                *incoming &= !equal;
                conflicts &= !checked;
            }
            while conflicts != 0 {
                let offset = conflicts.trailing_zeros() as usize;
                let row = word * 64 + offset;
                match work.compare(old, patch, row) {
                    Collision::Previous => {
                        keep = true;
                        *incoming &= !(1 << offset);
                    }
                    Collision::Incoming => {}
                    Collision::Object(value) => changes.push((row, value)),
                }
                conflicts &= conflicts - 1;
            }
        }
        work.flush();
        if let Some(changed) = changed {
            Bits::or(changed, &take);
            Bits::or(changed, &removed);
        }
        let none = changes.is_empty() && Bits::none(&take);
        let transfer = !none
            && changes.is_empty()
            && !keep
            && records
                .as_ref()
                .is_none_or(|record| record.value.len() == rows);
        let mut value = if none {
            if removed.is_empty() {
                return MergeResult::unchanged(old);
            }
            old.clone()
        } else if transfer {
            records.map_or_else(|| patch.clone(), |record| record.value)
        } else if let Some(value) = records
            .as_ref()
            .filter(|_| !keep && changes.is_empty())
            .and_then(|record| record.list_patch(patch, old, &take))
        {
            value
        } else if let Some(lists) = old.merge_lists(patch, &take) {
            debug_assert!(changes.is_empty() && records.is_none());
            lists
        } else {
            Census::domain("field routed rows", rows, size_of::<(usize, usize)>());
            let mut positions: Vec<_> = (0..rows)
                .map(|r| (usize::from(Bits::get(&take, r)), r))
                .collect();
            let mut sources = vec![old.clone(), patch.clone()];
            if !changes.is_empty() {
                Census::domain("field object merges", changes.len(), size_of::<Variable>());
                let mut values = Vec::with_capacity(changes.len());
                for (row, value) in changes {
                    positions[row] = (2, values.len());
                    values.push(value);
                }
                sources.push(Leaf::Any(values.into()));
            }
            if let Some(records) = records {
                let index = sources.len();
                for (at, row) in Bits::rows(&records.checked).enumerate() {
                    if Bits::get(&records.changed, row) {
                        positions[row] = (index, at);
                    }
                }
                sources.push(records.value);
            }
            Leaf::stitched(sources, positions.into())
        };
        // A complete transfer from the incoming leaf also carries its
        // explicit nulls. Only first-edge nulls in take may remain present.
        if transfer {
            if written.as_ref() != Some(&take) {
                value = masked(value, take);
            }
        } else if !removed.is_empty() {
            let mut live = Bits::ones(rows);
            for (bits, deleted) in live.iter_mut().zip(&removed) {
                *bits &= !deleted;
            }
            value = masked(value, live);
        }
        let ranks = if added.is_empty() && removed.is_empty() {
            Ranks::Same
        } else {
            Ranks::Changed { added, removed }
        };
        MergeResult { value, ranks }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::leaf::Records;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use serde_json::json;

    fn number(n: &str) -> Variable {
        Variable::Number(n.parse().unwrap())
    }

    #[test]
    fn owned_ending_keeps_dense_fields_and_masks_only_explicit_top_level_nulls() {
        let typed = Leaf::input(Column::new(Values::I64(&[3, 4])), 2);
        let handle = Variable::from(json!({"v":1}));
        let dynamic = Leaf::Any(Rc::from([handle.clone(), handle.clone()]));
        let mixed = Leaf::Any(Rc::from([Variable::Null, handle.clone()]));
        let input = Data::from_fields(
            2,
            vec![
                ("typed".into(), typed.clone()),
                ("dynamic".into(), dynamic.clone()),
                ("mixed".into(), mixed.clone()),
                ("nested.keep".into(), mixed.clone()),
            ],
        );
        inspect::record_columns();
        let result = input.into_ending();
        let log = inspect::columns();
        let count = |name| log.iter().filter(|e| **e == Domain(name, 2)).count();
        assert_eq!(count("dense field transfer"), 0, "{log:?}");
        assert_eq!(count("ending field retained"), 2, "{log:?}");
        assert_eq!(count("dynamic field values inspected"), 2, "{log:?}");
        assert_eq!(count("field merge masks"), 1, "{log:?}");
        assert!(result.fields[0].1.same(&typed));
        assert!(result.fields[1].1.same(&dynamic));
        assert!(!result.fields[2].1.present_at(0));
        assert!(mixed.present_at(0));
        assert!(result.fields[3].1.same(&mixed));
        handle.dot_insert("v", number("7"));
        let row = result.materialize_row(1).to_value();
        assert_eq!(row["dynamic"], json!({"v":7}));
        assert_eq!(row["mixed"], row["dynamic"]);
        assert_eq!(row["nested"]["keep"], row["dynamic"]);
    }

    #[test]
    fn only_complete_uniform_receivers_can_lend_their_member_columns() {
        use crate::compiled::runtime::Domain as Rows;
        use zen_types::variable::{Shape, VariableMap};
        let key = Symbol::from("k");
        let shape = Shape::of([&key]);
        let object = |values: Vec<Variable>| {
            Variable::from_object(VariableMap::from_shape(shape.clone(), values))
        };
        let valid = object(vec![Variable::Null]);
        let cells = Leaf::Any(Rc::from([valid.clone(), object(vec![number("2")])]));
        let fields = Rows::bind_receiver(&cells, None).unwrap();
        assert!(fields.fields[0].1.present_at(0));
        assert!(matches!(fields.fields[0].1.materialize(0), Variable::Null));
        assert!(!fields.materialize_field("absent").present_at(0));
        assert!(Rows::bind_receiver(&cells.pick(&Rc::from([1, 0])), None).is_none());
        assert!(Rows::bind_receiver(&masked(cells, vec![1]), None).is_none());
        for invalid in [
            Variable::Null,
            number("1"),
            object(vec![]),
            object(vec![Variable::Null, number("3")]),
            json!({"different":1}).into(),
        ] {
            let mixed = Leaf::Any(Rc::from([valid.clone(), invalid]));
            assert!(Rows::bind_receiver(&mixed, None).is_none());
        }
        for invalid in [
            Variable::from_object(VariableMap::from_shape(
                Shape::of([&key, &key]),
                [number("1"), number("2")],
            )),
            json!({"k.x":1}).into(),
        ] {
            assert!(Rows::bind_receiver(&Leaf::Any(Rc::from([invalid])), None).is_none());
        }
    }

    #[test]
    fn a_patch_reuses_only_its_own_receiver_and_keeps_unchanged_handles() {
        use crate::compiled::runtime::Domain as Rows;
        let old = Variable::from(json!({"k":1,"inside":[7],"nullable":null}));
        let other = Variable::from(json!({"k":1,"inside":[8],"nullable":null}));
        let source = Leaf::Any(Rc::from([old.clone(), old.clone()]));
        let fields = Rows::bind_receiver(&source, None).unwrap();
        let opened = [Opened::new(source.clone(), Object::record(fields))];
        let base = Data::from_fields(
            2,
            vec![
                ("a".into(), source),
                (
                    "b".into(),
                    Leaf::Any(Rc::from([other.clone(), other.clone()])),
                ),
            ],
        );
        let values = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let patch = Data::from_fields(
            2,
            vec![("a.k".into(), values.clone()), ("b.k".into(), values)],
        );
        inspect::record_columns();
        let result = base.clone().patch_opened(&patch, &opened);
        let work = inspect::columns();
        for event in [
            Domain("member receiver merges reused", 2),
            Domain("object receivers opened", 2),
        ] {
            assert_eq!(work.iter().filter(|e| **e == event).count(), 1, "{work:?}");
        }
        assert_eq!(
            work.iter()
                .filter(|e| **e == Domain("field dense numeric comparisons", 2))
                .count(),
            2,
            "{work:?}"
        );
        for row in 0..2 {
            let value = result.materialize_row(row);
            let expected = base
                .materialize_row(row)
                .patch_value(&patch.materialize_row(row));
            assert_eq!(
                serde_json::to_string(&value).unwrap(),
                serde_json::to_string(&expected).unwrap()
            );
            for (name, before) in [("a", &old), ("b", &other)] {
                let after = value.dot(name).unwrap();
                assert_eq!(
                    Rc::ptr_eq(&before.as_object().unwrap(), &after.as_object().unwrap()),
                    row == 0
                );
                assert!(Rc::ptr_eq(
                    &before.dot("inside").unwrap().as_array().unwrap(),
                    &after.dot("inside").unwrap().as_array().unwrap(),
                ));
            }
        }
        assert_eq!(old.to_value()["k"], 1);
        assert_eq!(other.to_value()["k"], 1);
    }

    #[test]
    fn dotted_changes_preserve_equal_receivers_and_snapshot_only_the_changed_shell() {
        let child = Variable::from(json!({"n":1}));
        let prior = Variable::from(json!({"first":0,"k":0,"last":2}));
        prior.dot_insert("k", number("1.00"));
        prior.dot_insert("shared", child.clone());
        let old = Leaf::Any(vec![prior.clone(); 3].into());
        let base = Data::from_fields(
            3,
            vec![("o".into(), old.clone()), ("copy".into(), old.clone())],
        );
        let patch = Data::from_fields(
            3,
            vec![
                (
                    "o.k".into(),
                    Leaf::input(Column::new(Values::I64(&[1, 1, 2])), 3),
                ),
                ("o.last".into(), masked(Leaf::nulls(3), vec![2])),
                ("o.missing".into(), Leaf::nulls(3)),
            ],
        );
        inspect::record_columns();
        let mut merged = base.patch(&patch);
        let work = inspect::columns();
        assert!(
            work.contains(&Domain("structural object merges", 3)),
            "{work:?}"
        );
        assert!(
            work.contains(&Domain("structural object changes", 2)),
            "{work:?}"
        );
        assert!(
            !work.iter().any(|e| matches!(
                e,
                Domain(
                    "field object merges" | "structural receiver materialized",
                    _
                )
            )),
            "{work:?}"
        );
        let result = &merged.fields[0].1;
        assert!(result.origin(0).unwrap().0.same(&old));
        for row in 0..3 {
            let expected = base
                .materialize_row(row)
                .patch_value(&patch.materialize_row(row));
            let actual = merged.materialize_row(row);
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                serde_json::to_string(&expected).unwrap()
            );
            let object = actual.dot("o").unwrap().as_object().unwrap();
            assert_eq!(Rc::ptr_eq(&object, &prior.as_object().unwrap()), row == 0);
            if row != 2 {
                let Variable::Number(k) = actual.dot("o.k").unwrap() else {
                    panic!()
                };
                assert_eq!(k.scale(), 2);
            }
        }
        prior.dot_insert("first", number("7"));
        merged.isolate_output(&[]);
        for row in 0..3 {
            let output = merged.materialize_row(row);
            assert_eq!(
                output.to_value()["o"]["first"],
                if row == 0 { 7 } else { 0 }
            );
            output.dot_insert("copy.first", number("8"));
            assert_eq!(
                output.to_value()["o"]["first"],
                if row == 0 { 8 } else { 0 }
            );
            assert_eq!(output.to_value()["o"]["shared"]["n"], 1);
            output.dot_insert("o.shared.n", number("9"));
            assert_eq!(output.to_value()["copy"]["shared"]["n"], 9);
        }
        assert_eq!(prior.to_value()["first"], 7);
        assert_eq!(child.to_value()["n"], 1);
    }

    #[test]
    fn selected_object_patches_keep_irregular_rows_local_and_new_nulls_intact() {
        let old = Leaf::Any(Rc::from([
            Variable::from(json!({"keep":1,"child":{"v":9}})),
            Variable::from(json!({"bad.key":true,"child":{"v":4}})),
            Variable::Null,
            Variable::from(json!({"child":{},"keep":2})),
            Variable::from(json!({"child":null})),
            Variable::from(json!({"keep":3})),
            Variable::from(json!({"child":{"v":5}})),
        ]));
        let mut patch = Data::from_fields(
            7,
            vec![
                ("o.child.v".into(), Leaf::nulls(7)),
                (
                    "o.after".into(),
                    Leaf::input(Column::new(Values::I64(&[1; 7])), 7),
                ),
            ],
        );
        patch.order = Some(vec![
            ("o.after".into(), Rc::from([0b0010101])),
            ("o.child.v".into(), Rc::from([0b1111111])),
            ("o.after".into(), Rc::from([0b1101010])),
        ]);
        patch.nulls = Some(Rc::from([0b1000000]));
        let base = Data::one("o".into(), masked(old, vec![0b1011111]));
        inspect::record_columns();
        let result = base.patch(&patch);
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("structural object merges", 3)),
            "{log:?}"
        );
        assert!(log.contains(&Domain("field object merges", 1)), "{log:?}");
        for row in 0..7 {
            let expected = base
                .materialize_row(row)
                .patch_value(&patch.materialize_row(row));
            assert_eq!(
                serde_json::to_string(&result.materialize_row(row)).unwrap(),
                serde_json::to_string(&expected).unwrap(),
                "row {row}"
            );
        }
        assert_eq!(
            result.materialize_row(0).to_value()["o"]["child"],
            json!({})
        );
        for row in [2, 4, 5] {
            assert_eq!(
                result.materialize_row(row).to_value()["o"]["child"],
                json!({"v":null})
            );
        }
    }

    #[test]
    fn an_unoccupied_rank_is_an_insertion_even_if_its_stored_payload_matches() {
        let mut old = Data::from_fields(
            2,
            vec![
                (
                    "k".into(),
                    Leaf::input(Column::new(Values::I64(&[2, 2])), 2),
                ),
                (
                    "after".into(),
                    Leaf::input(Column::new(Values::I64(&[3, 3])), 2),
                ),
            ],
        );
        old.order = Some(vec![
            ("k".into(), Rc::from([1])),
            ("after".into(), Rc::from([3])),
        ]);
        let base = Data::one("o".into(), Object::record(old));
        let patch = Data::one(
            "o.k".into(),
            Leaf::input(Column::new(Values::I64(&[2, 2])), 2),
        );
        let result = base.patch(&patch);
        for row in 0..2 {
            let expected = base
                .materialize_row(row)
                .patch_value(&patch.materialize_row(row));
            assert_eq!(
                serde_json::to_string(&result.materialize_row(row)).unwrap(),
                serde_json::to_string(&expected).unwrap()
            );
        }
    }

    #[test]
    fn picked_native_receivers_share_members_and_apply_live_parent_and_child_masks() {
        let fields = [
            ("keep", Column::new(Values::I64(&[2, 3, 4, 5]))),
            (
                "delete",
                Column::with_validity(Values::I64(&[9; 4]), &[5], 0),
            ),
        ];
        let source = Leaf::input(
            Column::with_validity(
                Values::Struct {
                    fields: &fields,
                    len: 4,
                },
                &[7],
                0,
            ),
            4,
        );
        let base = Data::one("o".into(), source.pick(&Rc::from([2, 3, 1, 0, 1])));
        let patch = Data::from_fields(
            5,
            vec![
                ("o.delete".into(), Leaf::nulls(5)),
                (
                    "o.add".into(),
                    masked(Leaf::input(Column::new(Values::I64(&[8; 5])), 5), vec![21]),
                ),
            ],
        );
        inspect::record_columns();
        let result = base.patch(&patch);
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("native receiver fields", 2)),
            "{log:?}"
        );
        assert!(
            log.contains(&Domain("structural object merges", 4)),
            "{log:?}"
        );
        assert!(
            !log.iter().any(|e| matches!(
                e,
                Domain(
                    "field object merges"
                        | "native object materialized"
                        | "structural receiver materialized",
                    _
                )
            )),
            "{log:?}"
        );
        for row in 0..5 {
            let expected = base
                .materialize_row(row)
                .patch_value(&patch.materialize_row(row));
            assert_eq!(result.materialize_row(row), expected);
        }
        assert_eq!(
            result.materialize_row(1).to_value(),
            json!({"o":{"delete":null}})
        );
    }

    #[test]
    fn nullable_record_writes_follow_effective_order_and_group_dotted_siblings() {
        let field = |n| Leaf::Any(vec![Variable::from(json!(n)); 4].into());
        let base = Data::from_fields(
            4,
            vec![
                ("before".into(), field(1)),
                ("nested.old".into(), masked(field(2), vec![0b0101])),
                ("existing".into(), field(3)),
            ],
        );
        let mut patch = Data::from_fields(
            4,
            vec![
                ("nested.first".into(), masked(Leaf::nulls(4), vec![0b1001])),
                ("middle".into(), field(4)),
                ("existing".into(), masked(Leaf::nulls(4), vec![0b1011])),
                ("nested.second".into(), Leaf::nulls(4)),
            ],
        );
        patch.nulls = Some(Rc::from([0b1000]));
        for ranked in [false, true] {
            if ranked {
                patch.order = Some(vec![
                    ("nested.second".into(), Rc::from([0b0010])),
                    ("middle".into(), Rc::from([0b0111])),
                    ("existing".into(), Rc::from([0b1011])),
                    ("nested.first".into(), Rc::from([0b1001])),
                    ("nested.second".into(), Rc::from([0b1101])),
                    ("middle".into(), Rc::from([0b1000])),
                ]);
            }
            let expected: Vec<_> = (0..4)
                .map(|r| {
                    base.materialize_row(r)
                        .patch_value(&patch.materialize_row(r))
                })
                .collect();
            inspect::record_columns();
            let output = base.patch(&patch);
            let joined = Data::join(&[base.clone(), patch.clone()], false);
            let log = inspect::columns();
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("whole value merge", _))));
            for (r, expected) in expected.iter().enumerate() {
                for actual in [&output, &joined] {
                    let row = actual.materialize_row(r);
                    assert_eq!(row.to_string(), expected.to_string(), "{ranked} / {r}");
                    assert_eq!(
                        serde_json::to_string(&row).unwrap(),
                        serde_json::to_string(expected).unwrap()
                    );
                }
            }
            assert_eq!(patch.materialize_row(3), Variable::Null);
            assert_eq!(
                output.materialize_row(3).to_value(),
                json!({"before":1,"existing":3})
            );
            assert_eq!(
                output.materialize_row(1).to_value()["nested"],
                json!({"second":null})
            );
        }
    }

    #[test]
    fn sparse_wide_endings_only_visit_columns_and_preserve_null_vs_missing() {
        let rows = 65;
        let fields: Vec<_> = (0..128)
            .map(|i| {
                let mut part = Data::one(
                    format!("v{i}").into(),
                    Leaf::Any(vec![Variable::from(json!(i)); rows].into()),
                );
                part.nulls = Some(Bits::of(rows, |row| row % 4 <= i % 4).into());
                part
            })
            .collect();
        inspect::record_columns();
        let out = Data::join(&fields, true);
        let work = inspect::columns();
        assert!(
            !work.iter().any(|e| matches!(
                e,
                Domain(
                    "record row materialized" | "whole value merge" | "field routed rows",
                    _
                )
            )),
            "{work:?}"
        );
        for row in 0..rows {
            let actual = out.materialize_row(row);
            for i in 0..128 {
                assert_eq!(actual.dot(&format!("v{i}")).is_some(), row % 4 > i % 4);
            }
        }
        let mut patch = Data::one("key".into(), Leaf::nulls(2));
        patch.nulls = Some(Rc::from([2]));
        let joined = Data::join(std::slice::from_ref(&patch), false);
        let ending = Data::join(std::slice::from_ref(&patch), true);
        assert_eq!(joined.materialize_row(0).to_value(), json!({"key":null}));
        assert_eq!(joined.materialize_row(1).to_value(), json!({}));
        assert_eq!(ending.materialize_row(0).to_value(), json!({}));
        assert_eq!(ending.materialize_row(1).to_value(), json!({}));
        let mut nullable_base = Data::one("old".into(), Leaf::nulls(2));
        nullable_base.nulls = Some(Rc::from([1]));
        let result = nullable_base.patch(&patch);
        assert_eq!(result.materialize_row(0).to_value(), json!({"key":null}));
        assert_eq!(result.materialize_row(1).to_value(), json!({"old":null}));
    }

    #[test]
    fn repeated_shared_nullable_writes_delete_only_nulls_and_keep_restored_ranks() {
        let value = Leaf::Any(Rc::from([number("1.00"), Variable::Null, number("2")]));
        let merged = Data::merge_field(Some(&value), &value, None).value;
        assert_eq!(merged.presence(3).unwrap(), vec![5]);
        assert_eq!(merged.materialize(0), number("1"));
        assert_eq!(merged.materialize(2), number("2"));
        let prior = Data::from_fields(
            3,
            vec![
                ("v".into(), value.clone()),
                (
                    "keep".into(),
                    Leaf::Any(vec![Variable::Bool(true); 3].into()),
                ),
            ],
        );
        let deleted = prior.patch(&Data::one("v".into(), value));
        let patch = Data::one("v".into(), Leaf::Any(vec![number("1"); 3].into()));
        let restored = deleted.patch(&patch).patch(&patch);
        let first = restored.materialize_row(0);
        let Variable::Number(v) = first.dot("v").unwrap() else {
            panic!()
        };
        assert_eq!(v.scale(), 2);
        assert_eq!(
            serde_json::to_string(&restored.materialize_row(1)).unwrap(),
            r#"{"keep":true,"v":1}"#
        );
        assert_eq!(restored.order.as_ref().unwrap().len(), 3);
    }

    #[test]
    fn dense_transfer_depends_on_the_actual_decimal_scales() {
        use crate::compiled::leaf::{Array, Store};
        let values =
            |mant, scale| Leaf::typed(Array::parts(Store::Scaled { mant, scale }, None, 2));
        let patch = values(vec![1, 2], vec![0, 0]);
        let prior = values(vec![1, 3], vec![0, 0]);
        assert!(Data::field(Some(&prior), &patch).same(&patch));
        let original = values(vec![10, 3], vec![1, 0]);
        let result = Data::field(Some(&original), &patch);
        let Variable::Number(n) = result.materialize(0) else {
            panic!()
        };
        assert_eq!(n.scale(), 1);
        assert_eq!(result.materialize(1), number("2"));
    }

    #[test]
    fn dense_receiver_words_preserve_both_prefixes_and_equal_decimal_forms() {
        use crate::compiled::leaf::{Array, Store};

        for replace_prefix in [false, true] {
            let mut before = vec![10; 130];
            let mut after = vec![1; 130];
            let mut prior = vec![1; 130];
            let mut next = vec![0; 130];
            if replace_prefix {
                after[..64].fill(2);
            }
            for i in [65, 127, 129] {
                after[i] = 3;
            }
            // Identical raw scales do not imply exact unboxed values
            // when Lane has to truncate a foreign scale.
            before[66] = 20;
            after[66] = 21;
            prior[66] = 29;
            next[66] = 29;
            let old = Leaf::typed(Array::parts(
                Store::Scaled {
                    mant: before,
                    scale: prior,
                },
                None,
                130,
            ));
            let patch = Leaf::input(
                Column::new(Values::Scaled {
                    mant: &after,
                    scale: &next,
                }),
                130,
            );
            // Simulate a sibling which already changed three receivers.
            let mut changed = [1, 8, 1];
            inspect::record_columns();
            let merged = Data::merge_member(Some(&old), &patch, None, Some(&mut changed), &[]);
            let work = inspect::columns();
            assert!(work.contains(&Domain("field dense numeric comparisons", 130)));
            assert!(work.contains(&Domain("field dense change words", 3)));
            assert!(work.contains(&Domain("field routed rows", 130)));
            assert!(merged.same_positions());
            assert_eq!(
                changed,
                [if replace_prefix { u64::MAX } else { 1 }, (1 << 63) | 10, 3]
            );
            for row in 0..130 {
                let a = old.materialize(row);
                let b = patch.materialize(row);
                let Variable::Number(want) = (if a == b { a } else { b }) else {
                    panic!()
                };
                let Variable::Number(got) = merged.value.materialize(row) else {
                    panic!()
                };
                assert_eq!(got.serialize(), want.serialize(), "row {row}");
            }
        }
    }

    #[test]
    fn a_dense_number_over_dynamic_cells_never_opens_containers() {
        let next = [Decimal::from(2); 6];
        let list = Variable::from(json!([1, 2]));
        let old = Leaf::Any(Rc::from([
            list.clone(),
            number("2.00"),
            Variable::Null,
            Variable::Bool(true),
            Variable::from(json!("2")),
            Variable::empty_object(),
        ]));
        let patch = Leaf::input(Column::new(Values::Dec(&next)), 6);
        let mut changed = [0];
        let handle = list.as_array().unwrap();
        let held = handle.borrow_mut();
        inspect::record_columns();
        let merged = Data::merge_member(Some(&old), &patch, None, Some(&mut changed), &[]);
        let work = inspect::columns();
        drop(held);
        assert_eq!(changed, [0b111101]);
        assert!(merged.same_positions());
        assert!(work.contains(&Domain("field dense dynamic comparisons", 6)));
        assert!(!work.iter().any(|event| matches!(
            event,
            Domain(
                "field merge masks"
                    | "field packed comparisons"
                    | "field scalar comparisons"
                    | "field value comparisons",
                _
            )
        )));
        for row in 0..6 {
            let Variable::Number(n) = merged.value.materialize(row) else {
                panic!()
            };
            assert_eq!(n, next[row]);
            assert_eq!(n.scale(), if row == 1 { 2 } else { 0 });
        }
    }

    #[test]
    fn full_validity_uses_numeric_words_without_erasing_decimal_forms() {
        let before = [Decimal::new(120, 2); 66];
        let mut mant = [12; 66];
        mant[64] = 23;
        let scale = [1; 66];
        let full = [1 << 63, u64::MAX, 1];
        let hole = [1 << 63, u64::MAX ^ (1 << 63), 1];
        let old = Leaf::input(Column::with_validity(Values::Dec(&before), &full, 63), 66);
        let values = Values::Scaled {
            mant: &mant,
            scale: &scale,
        };
        let patch = Leaf::input(Column::with_validity(values, &full, 63), 66);
        let mut changed = [1, 0];
        inspect::record_columns();
        let merged = Data::merge_member(Some(&old), &patch, None, Some(&mut changed), &[]);
        let log = inspect::columns();
        assert!(log.contains(&Domain("field dense numeric comparisons", 66)));
        assert!(!log
            .iter()
            .any(|event| matches!(event, Domain("field scalar comparisons", _))));
        assert!(merged.same_positions());
        assert_eq!(changed, [1, 1]);
        for (row, scale) in [(0, 2), (63, 2), (64, 1), (65, 2)] {
            let Variable::Number(n) = merged.value.materialize(row) else {
                panic!()
            };
            assert_eq!(n.scale(), scale);
        }
        for mask in [&hole[..], &full[..2]] {
            let sparse = Leaf::input(Column::with_validity(values, mask, 63), 66);
            assert!(MergeResult::numeric(&sparse, &patch, None).is_none());
            assert!(MergeResult::numeric(&old, &sparse, None).is_none());
        }
        let sparse = Leaf::input(Column::with_validity(values, &hole, 63), 66);
        let retained = Data::field(Some(&old), &sparse);
        assert_eq!(retained.materialize(64), number("1.20"));
        let removed = Leaf::input(Column::with_validity(values, &[], usize::MAX), 66);
        assert!(MergeResult::numeric(&old, &removed, None).is_none());
    }

    #[test]
    fn only_complete_direct_buffers_prove_numeric_replacement() {
        use zen_expression::lane::Decimal128;

        let foreign = Decimal128::new(&[2, i128::MAX], 0);
        let old = Leaf::input(Column::new(Values::I64(&[1, 2])), 2);
        let short = Leaf::input(
            Column::new(Values::Scaled {
                mant: &[1, 2],
                scale: &[0],
            }),
            2,
        );
        for other in [
            short.clone(),
            Leaf::input(Column::new(Values::I64(&[2])), 2),
            Leaf::input(Column::new(Values::Decimal128(&foreign)), 2),
            Leaf::input(Column::new(Values::Strs(&["1", "2"])), 2),
            Leaf::input(Column::new(Values::Date(&[None, None])), 2),
            Leaf::input(
                Column::new(Values::Bool {
                    bits: &[1],
                    offset: 0,
                }),
                2,
            ),
            Leaf::input(Column::with_validity(Values::I64(&[1, 2]), &[2], 1), 2),
            old.pick(&Rc::from([1, 0])),
            masked(old.clone(), vec![2]),
        ] {
            let mut changed = [2];
            assert!(MergeResult::numeric(&old, &other, Some(&mut changed)).is_none());
            assert!(MergeResult::numeric(&other, &old, Some(&mut changed)).is_none());
            assert_eq!(changed, [2]);
        }
        // A truncated cell is a present null, so it deletes an existing
        // value unless this is the first predecessor for the row.
        for first in [0, 2] {
            let merged = Data::merge_field(Some(&old), &short, Some(&[first]));
            assert!(merged.value.present_at(0));
            assert_eq!(merged.value.present_at(1), first != 0);
            assert_eq!(merged.value.materialize(1), Variable::Null);
        }
    }

    #[test]
    fn common_container_storage_is_not_always_shared_object_identity() {
        let children = [Variable::Null];
        let fields = [("n", Column::new(Values::Any(&children)))];
        let native = Leaf::input(
            Column::new(Values::Struct {
                fields: &fields,
                len: 1,
            }),
            1,
        );
        let projected = native.pick(&Rc::from([0]));
        for other in [&native, &projected] {
            let merged = Data::field(Some(&native), other);
            assert_eq!(merged.materialize(0).to_value(), json!({}));
        }
        let object = Variable::from(json!({"n":null}));
        let stable = Leaf::Any(Rc::from([object.clone()]));
        let picked = stable.pick(&Rc::from([0]));
        let merged = Data::field(Some(&stable), &picked);
        assert!(Rc::ptr_eq(
            &object.as_object().unwrap(),
            &merged.materialize(0).as_object().unwrap()
        ));
        assert_eq!(merged.materialize(0).to_value(), json!({"n":null}));
        let distinct = Leaf::Any(Rc::from([Variable::from(json!({"n":null}))]));
        assert_eq!(
            Data::field(Some(&stable), &distinct)
                .materialize(0)
                .to_value(),
            json!({})
        );
    }

    #[test]
    fn ending_collisions_relink_aliases_and_publication_still_removes_hidden_keys() {
        let original = Variable::from(json!({"v":1,"$nodes":{"private":true}}));
        let value = Leaf::Any(Rc::from([original.clone()]));
        let first = Data::one("target".into(), value.clone());
        let list = Leaf::Any(Rc::from([Variable::from_array(vec![original.clone()])]));
        let second = Data::from_fields(
            1,
            vec![
                ("alias".into(), value),
                ("a".into(), list.clone()),
                ("b".into(), list),
            ],
        );
        inspect::record_columns();
        let direct = Data::join(&[first.clone(), second.clone()], true);
        assert!(!inspect::columns()
            .iter()
            .any(|e| matches!(e, Domain("ending alias merge", _))));
        let row = direct.materialize_row(0);
        assert!(Rc::ptr_eq(
            &row.dot("target").unwrap().as_object().unwrap(),
            &row.dot("alias").unwrap().as_object().unwrap(),
        ));
        let change = Data::one("target.v".into(), Leaf::Any(Rc::from([number("2")])));
        inspect::record_columns();
        let mut merged = Data::join(&[first, second, change], true);
        assert!(inspect::columns().contains(&Domain("ending alias merge", 1)));
        merged.isolate_output(&["$nodes"]);
        let row = merged.materialize_row(0);
        assert_eq!(
            row.to_value(),
            json!({
                "target":{"v":2},"alias":{"v":2},"a":[{"v":2}],"b":[{"v":2}]
            })
        );
        assert!(Rc::ptr_eq(
            &row.dot("a").unwrap().as_array().unwrap(),
            &row.dot("b").unwrap().as_array().unwrap(),
        ));
        assert!(Rc::ptr_eq(
            &row.dot("target").unwrap().as_object().unwrap(),
            &row.dot("alias").unwrap().as_object().unwrap(),
        ));
        assert_eq!(original.dot("v").unwrap(), number("1"));
        assert!(original.dot("$nodes").is_some());
    }

    fn records(values: Vec<Variable>) -> Leaf<'static> {
        let n = values.len();
        Leaf::Records(Rc::new(Records::new(
            n,
            (0..=n as i32).collect::<Vec<_>>(),
            Bits::ones(n),
            vec![(
                Symbol::from("v"),
                Leaf::Any(values.into()),
                Bits::ones(n).into(),
            )],
            None,
        )))
    }

    fn plain(values: &[&str]) -> Leaf<'static> {
        let rows = values.len();
        crate::compiled::leaf::List::leaf(
            Leaf::Any(values.iter().map(|n| number(n)).collect()),
            (0..=rows as i32).collect(),
            Bits::ones(rows).into(),
        )
    }

    #[test]
    fn long_list_rewrites_visit_only_surviving_sources_at_capture() {
        let rows = 20;
        let mut current = records(vec![number("1.00"); rows]);
        let first = current.clone();
        let mut expected = vec![1; rows];
        let mut stale = None;
        let mut visits = 0;
        inspect::record_columns();
        for step in 0..600 {
            let row = 1 + step % (rows - 1);
            expected[row] = step + 2;
            let next = records(vec![number(&(step + 2).to_string()); rows]);
            if step == 0 {
                let Leaf::Records(list) = &next else { panic!() };
                stale = Some(Rc::downgrade(list));
            }
            current = Data::field(Some(&current), &masked(next, vec![1 << row]));
            let Leaf::Stitched(route) = &current else {
                panic!()
            };
            assert!(route.aligned_lists());
            let sources = route.parts().0;
            assert_eq!(sources.len(), (step + 2).min(rows));
            assert!(sources.iter().all(|s| matches!(s, Leaf::Records(_))));
            visits += sources.len();
            let snapshot = current.freeze_with(|_, value| value);
            assert!(snapshot.same(&current));
        }
        let log = inspect::columns();
        let units = |name| {
            log.iter()
                .filter_map(|event| match event {
                    Domain(op, count) if *op == name => Some(*count),
                    _ => None,
                })
                .sum::<usize>()
        };
        assert_eq!(units("aligned list sources"), visits);
        assert_eq!(units("identity dynamic cells inspected"), 0);
        assert!(units("identity row cells inspected") <= 600 * rows);
        assert_eq!(units("field routed rows"), 600 * rows);
        assert_eq!(units("record item objects"), 0);
        assert!(stale.unwrap().upgrade().is_none());
        for (row, n) in expected.into_iter().enumerate() {
            assert_eq!(current.materialize(row), Variable::from(json!([{"v": n}])));
            assert_eq!(current.origin(row).unwrap().1, row);
        }
        let owner = Rc::new(());
        let retained = first.lane_value(&owner, 0, None).as_array().unwrap();
        let winner = current.lane_value(&owner, 0, None).as_array().unwrap();
        assert!(Rc::ptr_eq(&retained, &winner));
        let Variable::Number(n) = winner.borrow()[0].dot("v").unwrap() else {
            panic!()
        };
        assert_eq!(n.scale(), 2);
    }

    #[test]
    fn aligned_history_keeps_late_loans_and_cold_captures_keep_the_old_values() {
        use crate::compiled::leaf::{List, ListMask};

        // The final row is present null. The preceding one is absent.
        let base = List::packed(
            Leaf::Any(vec![number("1"); 4].into()),
            Rc::from([0, 1, 2, 3, 4, 4]),
            ListMask::bind(vec![15], &Leaf::nulls(5)),
        );
        let original = masked(base.clone(), vec![0b10111]);
        let next = plain(&["1", "2", "3", "4", "5"]);
        let history = Data::field(Some(&original), &masked(next.clone(), vec![3]));
        let mut current = history.clone();
        let cold = history.freeze_with(|_, value| value);
        for i in 0..128 {
            let patch = plain(&["1", "2", if i % 2 == 0 { "7" } else { "8" }, "4", "5"]);
            current = Data::field(Some(&current), &masked(patch, vec![4]));
        }
        assert_eq!(current.presence(5), Some(vec![0b10111]));
        assert_eq!(current.valued(5), vec![7]);
        assert!(current.origin(3).is_none());
        assert!(current.present_at(4) && current.null(4));
        let owner = Rc::new(());
        let held = history.lane_value(&owner, 0, None).as_array().unwrap();
        held.borrow_mut().push(number("7"));
        assert!(Rc::ptr_eq(
            &held,
            &current.lane_value(&owner, 0, None).as_array().unwrap()
        ));
        assert_eq!(base.materialize(0).to_value(), json!([1, 7]));
        assert_eq!(cold.materialize(0).to_value(), json!([1]));
        let captured = current.freeze_with(|_, value| value);
        held.borrow_mut().clear();
        next.lane_value(&owner, 1, None)
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        assert_eq!(captured.materialize(0).to_value(), json!([1, 7]));
        assert_eq!(captured.materialize(1).to_value(), json!([2]));
        assert_eq!(history.materialize(1).to_value(), json!([]));
        assert_eq!(history.materialize(2).to_value(), json!([1]));
        assert_eq!(current.materialize(2).to_value(), json!([8]));
        let deleted = Data::field(Some(&current), &masked(Leaf::nulls(5), vec![2]));
        let Leaf::Stitched(route) = &deleted else {
            panic!()
        };
        assert!(!route.parts().0.iter().any(|part| part.same(&next)));
        assert_eq!(deleted.presence(5), Some(vec![0b10101]));
        let dense = deleted.materialize_column();
        assert!(!dense.valid(1) && !dense.valid(3));
        assert!(dense.valid(4) && dense.null(4));
        let Values::Any(cells) = dense.values else {
            panic!()
        };
        assert_eq!(cells[1], Variable::Null);
        assert_eq!(cells[3], Variable::Null);
    }

    #[test]
    fn aligned_captures_detach_only_the_winning_handles() {
        let hidden = Variable::from(json!({"private": true}));
        let live = Variable::from(json!({"n": 7}));
        let cold = records(vec![number("1"), hidden.clone(), number("3")]);
        let hot = records(vec![hidden.clone(), live.clone(), hidden]);
        let Leaf::Records(directory) = &hot else {
            panic!()
        };
        let retired = Rc::downgrade(directory);
        let route = Leaf::stitched(vec![cold, hot], Rc::from([(0, 0), (1, 1), (0, 2)]));
        let data = Data::one("v".into(), route);
        inspect::record_columns();
        let observation = data.fields[0].1.freeze_with(|_, value| value);
        let history = data.clone().private();
        let snapshot = data.snapshot();
        let log = inspect::columns();
        assert!(!log
            .iter()
            .any(|event| { matches!(event, Domain("identity dynamic cells inspected", _)) }));
        assert!(log.contains(&Domain("snapshot cells adapted", 1)));
        assert!(log.contains(&Domain("history detached cells", 1)));
        let mut output = data;
        output.isolate_output(&[]);
        assert!(retired.upgrade().is_none());
        live.dot_insert("n", number("9"));
        for frozen in [
            &observation,
            &history.fields[0].1,
            &snapshot.fields[0].1,
            &output.fields[0].1,
        ] {
            let dense = frozen.materialize_column();
            assert_eq!(dense.variable(0).to_value(), json!([{"v": 1}]));
            assert_eq!(dense.variable(1).to_value(), json!([{"v": {"n": 7}}]));
            assert_eq!(dense.variable(2).to_value(), json!([{"v": 3}]));
        }
    }

    #[test]
    fn repeated_weave_retains_its_future_secondary_loan_after_a_partial_write() {
        let source = plain(&["1", "2", "3"]);
        let earlier = Leaf::stitched(vec![source.clone()], Rc::from([(0, 0), (0, 0), (0, 2)]));
        let current = Data::field(Some(&earlier), &plain(&["1", "1", "4"]));
        let Leaf::Stitched(route) = &current else {
            panic!()
        };
        assert!(!route.aligned_lists());
        assert!(route.parts().0[0].same(&earlier));
        let owner = Rc::new(());
        let primary = earlier.lane_value(&owner, 1, None).as_array().unwrap();
        let secondary = current.lane_value(&owner, 0, None).as_array().unwrap();
        assert!(!Rc::ptr_eq(&primary, &secondary));
        secondary.borrow_mut().clear();
        assert_eq!(earlier.materialize(0).to_value(), json!([]));
        assert_eq!(source.materialize(0).to_value(), json!([1]));
        assert_eq!(current.materialize(1).to_value(), json!([1]));
        assert_eq!(current.materialize(2).to_value(), json!([4]));
    }

    #[test]
    fn equal_physical_keys_do_not_hide_distinct_gather_edits() {
        use crate::compiled::leaf::{Dated, Dating};

        struct Pass;
        impl Dating for Pass {
            fn convert(&self, _: &Variable) -> Option<Variable> {
                None
            }

            fn within(&self, _: &str) -> Option<Rc<dyn Dating>> {
                None
            }
        }

        let raw = plain(&["1", "2"]);
        let dated = Dated::leaf(raw.clone(), 2, Rc::new(Pass));
        let Leaf::Dated(declaration) = &dated else {
            panic!()
        };
        let _ = declaration.dense();
        let object = Object::record(Data::one("a".into(), raw.clone()));
        let owner = Rc::new(());
        let rows: Rc<[usize]> = Rc::from([0, 1]);
        for base in [&raw, &object, &dated] {
            let array = |value: Variable| {
                let items = if value.is_object() {
                    value.dot("a").unwrap()
                } else {
                    value
                };
                items.as_array().unwrap()
            };
            let left = base.pick(&rows);
            let right = base.pick(&rows);
            array(left.lane_value(&owner, 0, None)).borrow_mut().clear();
            let old = array(left.lane_value(&owner, 1, None));
            let new = array(right.lane_value(&owner, 0, None));
            let result = Data::field(Some(&left), &right);
            assert!(Rc::ptr_eq(&new, &array(result.materialize(0))));
            assert!(Rc::ptr_eq(&old, &array(result.materialize(1))));
            if let Leaf::Stitched(route) = &result {
                assert!(!route.aligned_lists());
            }
            assert_eq!(array(left.materialize(0)).borrow().len(), 0);
        }
    }

    #[test]
    fn consecutive_dotted_returns_forward_the_packed_list_operands() {
        let base = Data::one(
            "dst".into(),
            Leaf::Any(vec![Variable::from(json!({"old":true})); 2].into()),
        );
        let hits = records(vec![number("3.0"), number("5")]);
        let result = records(vec![number("7"), number("9")]);
        inspect::record_columns();
        let output = base
            .patch(&Data::one("dst.hits".into(), hits.clone()))
            .patch(&Data::one("dst.result".into(), result.clone()));
        assert!(output.materialize_field("dst.hits").same(&hits));
        assert!(output.materialize_field("dst.result").same(&result));
        let work = inspect::columns();
        assert_eq!(
            work.iter()
                .filter(|e| **e == Domain("structural object merges", 2))
                .count(),
            2,
            "{work:?}"
        );
        assert!(
            !work.iter().any(|e| matches!(
                e,
                Domain(
                    "field object merges"
                        | "structural receiver materialized"
                        | "record item objects",
                    _
                )
            )),
            "{work:?}"
        );
        assert_eq!(
            output.materialize_row(1).to_value(),
            json!({"dst":{"old":true,"hits":[{"v":5}],"result":[{"v":9}]}})
        );
    }

    // Check the chosen source as well as the decoded value. Variable
    // equality alone would miss changes of scale, key order and alias.
    fn compare_lists<'a>(a: &Leaf<'a>, b: &Leaf<'a>, equal: &[bool]) {
        for (left, right) in [(a, b), (b, a)] {
            inspect::record_columns();
            let output = Data::field(Some(left), right);
            let work = inspect::columns();
            assert!(
                !work.iter().any(|event| matches!(
                    event,
                    Domain(
                        "field value comparisons"
                            | "native list materialized"
                            | "native object materialized"
                            | "record item objects"
                            | "list items materialized"
                            | "structural receiver materialized",
                        _
                    )
                )),
                "{work:?}"
            );
            assert_eq!(output.len(), equal.len());
            for (row, &same) in equal.iter().enumerate() {
                let previous = left.materialize(row);
                let incoming = right.materialize(row);
                assert_eq!(previous == incoming, same, "row {row}");
                let expected = if same { left } else { right };
                let (source, at) = expected.origin(row).unwrap();
                let (actual, index) = output.origin(row).unwrap();
                assert!(source.same(actual) && at == index, "row {row}");
                let value = output.materialize(row);
                assert_eq!(
                    serde_json::to_string(&value).unwrap(),
                    serde_json::to_string(&expected.materialize(row)).unwrap(),
                    "row {row}"
                );
            }
        }
    }

    #[test]
    fn list_collision_checks_stored_arity_before_looking_up_a_native_field() {
        use zen_types::variable::{Shape, VariableMap};
        let keys = [Symbol::from("other"), Symbol::from("x")];
        let short = Variable::from_object(VariableMap::from_shape(Shape::of(&keys), [number("9")]));
        let fields = [("x", Column::new(Values::I64(&[9])))];
        let items = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let previous = Leaf::Any(Rc::from([Variable::from_array(vec![short])]));
        let stored = Leaf::Any(Rc::from([Variable::from(json!([{"x":9}]))]));
        let native = Leaf::input(
            Column::new(Values::List {
                offsets: &[0, 1],
                child: (&items).into(),
            }),
            1,
        );
        for incoming in [&stored, &native] {
            let merged = Data::field(Some(&previous), incoming);
            assert_eq!(merged.materialize(0).to_value(), json!([{"x":9}]));
        }
    }

    #[test]
    fn native_and_packed_lists_respect_item_masks_duplicate_names_and_logical_offsets() {
        let fields = [
            ("v", Column::new(Values::I64(&[1, 2, 3, 4, 5]))),
            ("v", Column::with_validity(Values::I64(&[9; 5]), &[8], 0)),
            ("extra", Column::with_validity(Values::Any(&[]), &[33], 0)),
        ];
        let items = Column::with_validity(
            Values::Struct {
                fields: &fields,
                len: 5,
            },
            &[0b111101],
            0,
        );
        let list = Column::new(Values::List {
            offsets: &[0, 3, 4, 4, 6],
            child: (&items).into(),
        });
        let native = Leaf::input(
            Column::new(Values::Dict {
                keys: &[1, 0, 2, 3, 0],
                values: (&list).into(),
            }),
            5,
        );
        let v = Leaf::Any(Rc::from([
            number("1.00"),
            number("2"),
            number("3"),
            number("4"),
            number("5"),
            Variable::Null,
        ]));
        let packed = Leaf::Records(Rc::new(Records::new(
            4,
            vec![0, 3, 4, 4, 6],
            vec![15],
            vec![
                (Symbol::from("extra"), Leaf::nulls(6), Rc::from([1])),
                (Symbol::from("v"), v, Rc::from([63])),
            ],
            Some(Rc::from([2])),
        )));
        let picked = packed.pick(&Rc::from([1, 0, 2, 3, 0]));
        compare_lists(&native, &picked, &[false, true, true, false, true]);
        inspect::record_columns();
        let chosen = Data::field(Some(&picked), &native);
        let log = inspect::columns();
        assert!(
            log.contains(&Domain("list comparison layouts", 1)),
            "{log:?}"
        );
        assert!(log.contains(&Domain("list comparison items", 9)), "{log:?}");
        let row = chosen.materialize(1).as_array().unwrap();
        let Variable::Number(v) = row.borrow()[0].dot("v").unwrap() else {
            panic!()
        };
        assert_eq!(v.scale(), 2);
    }

    #[test]
    fn empty_item_layout_only_equals_rows_without_present_fields() {
        let packed = |fields| {
            Leaf::Records(Rc::new(Records::new(
                2,
                vec![0, 1, 2],
                vec![3],
                fields,
                None,
            )))
        };
        let empty = packed(vec![]);
        let sparse = packed(vec![(Symbol::from("v"), Leaf::nulls(2), Rc::from([2]))]);
        compare_lists(&empty, &sparse, &[true, false]);
    }

    #[test]
    fn ranked_paths_compare_literal_members_and_preserve_the_winning_order() {
        let path = Symbol::from(format!("obj.{}", DotPath::escape("n.n")));
        let numbers = Leaf::Any(Rc::from([number("1.00"), number("2.0"), number("3.0")]));
        let tag = (Symbol::from("tag"), Leaf::nulls(3), Rc::<[u64]>::from([3]));
        let packed = Leaf::Records(Rc::new(
            Records::new(
                3,
                vec![0, 1, 2, 3],
                vec![7],
                vec![(path.clone(), numbers.clone(), Rc::from([7])), tag.clone()],
                None,
            )
            .with_order(Some(vec![
                (path.clone(), numbers.clone(), Rc::from([5])),
                tag,
                (path, numbers, Rc::from([2])),
            ])),
        ));
        let dynamic = Leaf::Any(Rc::from([
            Variable::from(json!([{"tag":null,"obj":{"n.n":1}}])),
            Variable::from(json!([{"obj":{"n.n":2},"tag":null,"extra":null}])),
            Variable::from(json!([{"obj":{"n":{"n":3}}}])),
        ]));
        compare_lists(&packed, &dynamic, &[true, false, false]);
        let output = Data::field(Some(&dynamic), &packed);
        assert!(Rc::ptr_eq(
            &dynamic.materialize(0).as_array().unwrap(),
            &output.materialize(0).as_array().unwrap()
        ));
        let row = serde_json::to_string(&output.materialize(1)).unwrap();
        assert!(row.starts_with(r#"[{"tag":null,"obj":{"n.n":"#), "{row}");
    }

    #[test]
    fn nested_lists_compare_objects_and_selected_descendants_without_building_shells() {
        use crate::compiled::leaf::List;
        let objects = Object::record(Data::from_fields(
            3,
            vec![
                (
                    "obj.child".into(),
                    records(vec![number("1"), number("2"), number("3")]),
                ),
                ("code".into(), masked(Leaf::nulls(3), vec![5])),
            ],
        ));
        let list = List::leaf(objects, Rc::from([0, 2, 3]), Rc::from([3]));
        let nested = List::leaf(list, Rc::from([0, 1, 2]), Rc::from([3]));
        let dynamic = Leaf::Any(Rc::from([
            Variable::from(json!([[
                {"obj":{"child":[{"v":1}]},"code":null},
                {"obj":{"child":[{"v":2}]}}
            ]])),
            Variable::from(json!([[{"obj":{"child":[{"v":4}]},"code":null}]])),
        ]));
        compare_lists(&nested, &dynamic, &[true, false]);
    }

    #[test]
    fn list_collision_keeps_shared_writes_local_to_the_selected_request() {
        let shared = Variable::from(json!({"v":1}));
        let old = Leaf::Any(vec![Variable::from_array(vec![shared.clone()]); 2].into());
        let patch = records(vec![number("1"), number("2")]);
        let mut output = Data::from_fields(
            2,
            vec![
                ("items".into(), Data::field(Some(&old), &patch)),
                ("alias".into(), Leaf::Any(vec![shared.clone(); 2].into())),
            ],
        );
        output.isolate_output(&[]);
        let first = output.materialize_row(0);
        first.dot_insert("alias.v", number("9"));
        assert_eq!(first.to_value()["items"][0]["v"], 9);
        let second = output.materialize_row(1);
        assert_eq!(second.to_value()["alias"]["v"], 1);
        second.dot_insert("alias.v", number("8"));
        assert_eq!(second.to_value()["items"][0]["v"], 2);
        assert_eq!(shared.dot("v").unwrap(), number("1"));
    }

    #[test]
    fn layered_objects_in_lists_apply_only_the_selected_writes() {
        use crate::compiled::leaf::List;
        let objects = Object::record(Data::from_fields(
            2,
            vec![
                ("v".into(), Leaf::Any(vec![number("1"); 2].into())),
                (
                    "v".into(),
                    masked(Leaf::Any(vec![number("2"); 2].into()), vec![1]),
                ),
            ],
        ));
        let nested = List::leaf(objects, Rc::from([0, 1, 2]), Rc::from([3]));
        let prior = Leaf::Any(vec![Variable::from(json!([{"v":2}])); 2].into());
        let output = Data::field(Some(&prior), &nested);
        assert!(output.origin(0).unwrap().0.same(&prior));
        assert!(output.origin(1).unwrap().0.same(&nested));
    }

    #[test]
    fn packed_origin_includes_the_selected_cell_and_comparison_retains_old_form() {
        let left = records(vec![number("1.00"), number("2.0"), number("3.00")]);
        let right = records(vec![number("1"), number("4"), number("3")]);
        let reversed = left.pick(&Rc::from([2, 1, 0]));
        let patch = Leaf::stitched(
            vec![Leaf::masked(reversed, &Rc::from([0b101])), right.clone()],
            Rc::from([(0, 2), (1, 1), (0, 0)]),
        );
        inspect::record_columns();
        let result = Data::field(Some(&left), &patch);
        let mixed = Data::field(Some(&left), &right);
        let swapped = Data::field(Some(&left), &left.pick(&Rc::from([2, 1, 0])));
        let work = inspect::columns();
        assert!(work.contains(&Domain("field shared cells", 2)), "{work:?}");
        assert!(
            work.contains(&Domain("list comparison alignments", 1)),
            "{work:?}"
        );
        assert!(
            !work
                .iter()
                .any(|e| matches!(e, Domain("record item objects", _))),
            "{work:?}"
        );
        for value in [result, mixed] {
            let (base, row) = value.origin(0).unwrap();
            assert!(base.same(&left) && row == 0);
            let (base, row) = value.origin(1).unwrap();
            assert!(base.same(&right) && row == 1);
            assert_eq!(value.materialize(1).to_value(), json!([{"v":4}]));
        }
        assert_eq!(swapped.materialize(0).to_value(), json!([{"v":3}]));
        assert_eq!(swapped.materialize(2).to_value(), json!([{"v":1}]));
        let hidden = masked(left.clone(), vec![5]);
        let result = Data::field(Some(&right), &hidden);
        assert_eq!(result.materialize(1).to_value(), json!([{"v":4}]));
    }
}
