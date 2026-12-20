//! A merge retains earlier representations of equal values and the ranks
//! of occupied fields. The two are separate from parent row validity.
use super::*;
use crate::compiled::census::Census;
use crate::compiled::leaf::ListComparison;
use crate::compiled::runtime::Domain;
use std::borrow::Cow;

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

// Coordinates in the parent field and the corresponding compact record.
// Only rows with a real change can take the new shell. The others must
// continue to resolve to the original receiver, including later writes.
struct RecordMerge<'a> {
    checked: Vec<u64>,
    changed: Vec<u64>,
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
    ) -> Option<Self> {
        let rows = patch.len();
        let mut checked = take.to_vec();
        if let Some(previous) = previous {
            Bits::and(&mut checked, previous);
        }
        if Bits::none(&checked) {
            return None;
        }
        let source = Self::source(old);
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
            None => Self::fields(old, selected.as_ref())?.into_owned().writes(),
        };
        if base.nulls.is_some() {
            return None;
        }
        let incoming = Self::fields(patch, selected.as_ref())?;
        let mut changed = vec![0; base.rows.div_ceil(64)];
        Census::domain("structural object merges", base.rows, 0);
        let result = base.combine_fields(&incoming, Some(&mut changed));
        if cfg!(test) || Census::on() {
            let updates = changed.iter().map(|word| word.count_ones() as usize).sum();
            Census::domain("structural object changes", updates, 0);
        }
        let changed = if let Some(at) = selected {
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
            value: Object::record(result),
        })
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
        if i == j && a.same(b) && !a.reconstructs_object() && !matches!(a, Leaf::Dated(_)) {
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
        if let Some(matches) = self.lists.equal(a, i, b, j) {
            self.packed += 1;
            return equal(matches);
        }
        let left = a.materialize(i);
        self.fallback += 1;
        let right = b.materialize(j);
        if left.is_object() && right.is_object() {
            let merged = left.merge_nested(&right);
            if let (Variable::Object(a), Variable::Object(b)) = (&left, &merged) {
                if Rc::ptr_eq(a, b) {
                    return Collision::Previous;
                }
            }
            return Collision::Object(merged);
        }
        equal(left == right)
    }
}

impl<'a> Data<'a> {
    pub(in crate::compiled::runtime) fn field(
        old: Option<&Leaf<'a>>,
        patch: &Leaf<'a>,
    ) -> Leaf<'a> {
        // A dynamic result carries every row explicitly. A fresh field
        // only needs a mask once a real null is found, including in the
        // silent ending of a mapped decision.
        if let (None, Leaf::Any(values)) = (old, patch) {
            Census::domain("dynamic field values inspected", values.len(), 0);
            let mut nulls = values
                .iter()
                .enumerate()
                .filter_map(|(i, value)| matches!(value, Variable::Null).then_some(i));
            let Some(first) = nulls.next() else {
                Census::domain("dense field transfer", values.len(), 0);
                return patch.clone();
            };
            Census::domain("field merge masks", values.len(), 0);
            let mut present = Bits::ones(values.len());
            Bits::set(&mut present, first, false);
            for row in nulls {
                Bits::set(&mut present, row, false);
            }
            return Leaf::masked(patch.clone(), &present.into());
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
        Self::merge_member(old, patch, first, None)
    }

    pub(super) fn merge_member(
        old: Option<&Leaf<'a>>,
        patch: &Leaf<'a>,
        first: Option<&[u64]>,
        changed: Option<&mut [u64]>,
    ) -> MergeResult<'a> {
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
            RecordMerge::bind(old, patch, previous.as_deref(), &take)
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
