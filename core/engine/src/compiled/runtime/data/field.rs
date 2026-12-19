//! A merge retains earlier representations of equal values and the ranks
//! of occupied fields. The two are separate from parent row validity.
use super::*;
use crate::compiled::census::Census;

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

#[derive(Default)]
struct Work {
    shared: usize,
    packed: usize,
    scalars: usize,
    fallback: usize,
}

impl Work {
    fn flush(self) {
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

    fn compare<'a>(&mut self, old: &Leaf<'a>, patch: &Leaf<'a>, row: usize) -> Collision {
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
        if let Some(matches) = a.scalar_equal(i, b, j) {
            self.scalars += 1;
            return equal(matches);
        }
        if let (Leaf::Records(l), Leaf::Records(r)) = (a, b) {
            if let Some(matches) = l.scalar_equal(i, r, j) {
                self.packed += 1;
                return equal(matches);
            }
        }
        if matches!(a, Leaf::List(_) | Leaf::Records(_))
            || matches!(b, Leaf::List(_) | Leaf::Records(_))
        {
            let left = a.read().shape(i);
            let right = b.read().shape(j);
            if left != right || left == Shape::List(0) {
                self.packed += 1;
                return equal(left == right);
            }
        }
        let left = a.materialize(i);
        if matches!(b, Leaf::Records(r) if r.replaces(j, &left)) {
            Census::domain("list structural replacement", 1, 0);
            return Collision::Incoming;
        }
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
                MergeResult::fresh(patch.clone())
            };
        }
        if old.is_some_and(|old| patch.replaces_dense(old)) {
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
            let value = if written.as_ref() == Some(&take) {
                patch.clone()
            } else {
                masked(patch.clone(), take)
            };
            return MergeResult::fresh(value);
        };
        debug_assert_eq!(old.len(), rows);
        let previous = old.presence(rows);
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
        let none = changes.is_empty() && Bits::none(&take);
        let transfer = !none && changes.is_empty() && !keep;
        let mut value = if none {
            if removed.is_empty() {
                return MergeResult::unchanged(old);
            }
            old.clone()
        } else if transfer {
            patch.clone()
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
