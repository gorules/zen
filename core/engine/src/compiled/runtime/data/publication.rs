//! A Column is a public capability. Even a validity mask cannot hide a
//! borrowed Variable from a caller inspecting the underlying Values::Any.
//! Establish ownership before exporting a row, column or record view, or
//! retaining mutable operands for a later trace reader.
use super::super::observation::movement;
use super::super::Domain;
use super::{contains_handles, detach, masked, Copies, Data, Leaf, Rc, Variable};
use crate::compiled::census::Census;
use crate::compiled::leaf::{List, Records};
use std::ops::Range;
use zen_types::path::DotPath;

#[derive(Clone, Copy)]
enum Destination {
    Output,
    Snapshot,
    Observation,
}

// Visit only physical leaves with mutable payloads. All positions reached
// through one outer row, even through nested lists, share a single memo.
// Changing a leaf also discards caches containing the original handles.
enum Transfer<'a> {
    Cells(Leaf<'a>, Vec<Variable>),
    Records(Rc<Records<'a>>, Vec<(usize, Self)>),
    List(Rc<List<'a>>, Box<Self>),
}

impl<'a> Transfer<'a> {
    fn bind(leaf: &Leaf<'a>, hidden: &[&str]) -> Option<Self> {
        match leaf {
            Leaf::Records(records) => {
                // A hidden physical member can be the only evidence of an
                // empty parent. Keep the established row cleaning rule here.
                if !hidden.is_empty()
                    && records.fields().iter().any(|(key, _, _)| {
                        key.as_str()
                            .split('.')
                            .any(|k| hidden.contains(&DotPath::unescape(k).as_ref()))
                    })
                {
                    return Some(Self::cells(leaf));
                }
                let fields: Vec<_> = records
                    .fields()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, value, _))| Some((i, Self::bind(value, hidden)?)))
                    .collect();
                (!fields.is_empty()).then(|| Self::Records(records.clone(), fields))
            }
            Leaf::List(list) => {
                let child = Self::bind(&list.child, hidden)?;
                Some(Self::List(list.clone(), Box::new(child)))
            }
            Leaf::Dated(dated) => Self::bind(dated.dense(), hidden),
            _ if leaf.scalar() => None,
            // Never search through dynamic history. Detachment below drops
            // hidden keys before processing their values. Structural native
            // keys also need cleaning when there are no mutable handles.
            _ if !contains_handles(leaf) && (hidden.is_empty() || !leaf.holds_key(hidden)) => None,
            _ => {
                // Use compact item coordinates for repeated selections.
                // Binding the original record would isolate by source row.
                if let Some(records) = leaf.records() {
                    return Self::bind(&Leaf::Records(records), hidden);
                }
                match Domain::transfer_list(leaf) {
                    Some(list) => Self::bind(&list, hidden),
                    None => Some(Self::cells(leaf)),
                }
            }
        }
    }

    fn cells(leaf: &Leaf<'a>) -> Self {
        Self::Cells(leaf.clone(), Vec::with_capacity(leaf.len()))
    }

    fn append(
        &mut self,
        rows: Range<usize>,
        request: &mut Request<'_>,
        mut project: impl FnMut(usize, Variable) -> Variable,
    ) {
        // Internal list offsets are rebased and monotone. The complete
        // physical range, including masked items, is public in records().
        let children = |offsets: &[i32]| offsets[rows.start] as usize..offsets[rows.end] as usize;
        match self {
            Self::Records(records, fields) => {
                let items = children(records.offsets());
                for (_, field) in fields {
                    field.append(items.clone(), request, unchanged);
                }
            }
            Self::List(list, child) => child.append(children(&list.offsets), request, unchanged),
            Self::Cells(leaf, values) => {
                for i in rows {
                    let mut value = project(i, leaf.materialize(i));
                    request.isolate(&mut value);
                    values.push(value);
                }
            }
        }
    }

    fn finish(self, destination: Destination) -> Leaf<'a> {
        match self {
            Self::Cells(source, values) => {
                let count = values.len();
                let width = size_of::<Variable>();
                match destination {
                    Destination::Output => Census::domain("output cells adapted", count, width),
                    Destination::Snapshot => Census::domain("snapshot cells adapted", count, width),
                    Destination::Observation => movement("trace frozen cells", count, width),
                }
                let present = source.presence(values.len());
                let output = Leaf::Any(values.into());
                match present {
                    Some(bits) => masked(output, bits),
                    None => output,
                }
            }
            Self::List(list, child) => List::leaf(
                child.finish(destination),
                list.offsets.clone(),
                list.valid.clone(),
            ),
            Self::Records(records, fields) => {
                let mut changes = fields.into_iter().peekable();
                let mut slot = 0;
                let result = records.map_fields(|leaf| {
                    let i = slot;
                    slot += 1;
                    match changes.next_if(|(index, _)| *index == i) {
                        Some((_, field)) => field.finish(destination),
                        None => leaf,
                    }
                });
                Leaf::Records(Rc::new(result.expect("changed record field")))
            }
        }
    }
}

fn unchanged(_: usize, value: Variable) -> Variable {
    value
}

struct Request<'h> {
    hidden: &'h [&'h str],
    copies: Copies,
}

impl Request<'_> {
    // The graph row adapter and native columns construct fresh shells.
    // Transfer them directly and visit only their mutable descendants.
    // A borrowed field must be copied even if its parent was unique.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn isolate(&mut self, value: &mut Variable) {
        match value {
            Variable::Object(object) => {
                if let Some(object) = Rc::get_mut(object) {
                    let fields = object.get_mut();
                    for key in self.hidden {
                        fields.remove_str(key);
                    }
                    for child in fields.values_mut() {
                        if matches!(child, Variable::Object(_) | Variable::Array(_)) {
                            self.isolate(child);
                        }
                    }
                    return;
                }
            }
            Variable::Array(items) => {
                if let Some(items) = Rc::get_mut(items) {
                    for child in items.get_mut() {
                        if matches!(child, Variable::Object(_) | Variable::Array(_)) {
                            self.isolate(child);
                        }
                    }
                    return;
                }
            }
            _ => return,
        }
        *value = detach(value, &mut self.copies, self.hidden);
    }
}

fn report(rows: usize, containers: usize, slots: usize) {
    if containers != 0 {
        Census::domain("output rows isolated", rows, 0);
        Census::domain("output containers copied", containers, 0);
        Census::domain(
            "output container slots copied",
            slots,
            size_of::<Variable>(),
        );
    }
}

impl Data<'_> {
    pub(crate) fn public_value(mut value: Variable, hidden: &[&str]) -> Variable {
        let mut request = Request {
            hidden,
            copies: Copies::default(),
        };
        request.isolate(&mut value);
        report(1, request.copies.containers, request.copies.slots);
        value
    }

    pub(crate) fn snapshot(&self) -> Self {
        let mut snapshot = self.clone();
        snapshot.transfer(&[], Destination::Snapshot);
        snapshot
    }

    pub(crate) fn isolate_output(&mut self, hidden: &[&str]) {
        self.transfer(hidden, Destination::Output);
    }

    fn transfer(&mut self, hidden: &[&str], destination: Destination) {
        let mut work: Vec<_> = self
            .fields
            .iter()
            .enumerate()
            .filter_map(|(i, (_, leaf))| Some((i, Transfer::bind(leaf, hidden)?)))
            .collect();
        if work.is_empty() {
            return;
        }
        destination.copy_rows(self.rows, hidden, |row, request| {
            for (_, transfer) in &mut work {
                transfer.append(row..row + 1, request, unchanged);
            }
        });
        for (i, transfer) in work {
            *self.fields.leaf_mut(i) = transfer.finish(destination);
        }
    }
}

impl Leaf<'_> {
    // A raw result or changed register needs no temporary Data or field
    // vector. Only opaque root cells can have a host projection. Nested
    // list items and record members retain all of their user fields.
    pub(in crate::compiled::runtime) fn freeze_with(
        &self,
        mut project: impl FnMut(usize, Variable) -> Variable,
    ) -> Self {
        let Some(mut transfer) = Transfer::bind(self, &[]) else {
            return self.clone();
        };
        Destination::Observation.copy_rows(self.len(), &[], |row, request| {
            transfer.append(row..row + 1, request, &mut project);
        });
        transfer.finish(Destination::Observation)
    }
}

impl Destination {
    fn copy_rows(
        self,
        len: usize,
        hidden: &[&str],
        mut append: impl FnMut(usize, &mut Request<'_>),
    ) {
        let mut request = Request {
            hidden,
            copies: Copies::default(),
        };
        let mut rows = 0;
        let mut containers = 0;
        let mut slots = 0;
        for row in 0..len {
            append(row, &mut request);
            rows += usize::from(request.copies.containers != 0);
            containers += request.copies.containers;
            slots += request.copies.slots;
            request.copies.clear();
        }
        if containers == 0 {
            return;
        }
        match self {
            Destination::Output => report(rows, containers, slots),
            Destination::Snapshot => {
                Census::domain("snapshot rows isolated", rows, 0);
                Census::domain("snapshot containers copied", containers, 0);
                Census::domain(
                    "snapshot container slots copied",
                    slots,
                    size_of::<Variable>(),
                );
            }
            Destination::Observation => {
                movement("trace rows isolated", rows, 0);
                movement("trace containers copied", containers, 0);
                movement("trace container slots copied", slots, size_of::<Variable>());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use crate::compiled::{ColumnarOutput, OutputColumn};
    use serde_json::json;
    use zen_expression::lane::{Column, Dictionary, Values};
    use zen_types::symbol::Symbol;

    fn publish<'a>(mut data: Data<'a>) -> ColumnarOutput<'a> {
        data.isolate_output(&["$nodes"]);
        ColumnarOutput {
            rows: data.rows,
            columns: data
                .fields
                .into_iter()
                .map(|(key, leaf)| OutputColumn::field(key, leaf))
                .collect(),
            errors: vec![None; data.rows],
            paths: Default::default(),
            traces: None,
        }
    }

    #[test]
    fn record_views_copy_only_mutable_fields_with_the_outer_request() {
        let original = Variable::from(json!({"x":1,"$nodes":{"hidden":true}}));
        let handles = Leaf::Any(vec![original.clone(); 3].into());
        let values = [3, 5, 8];
        let numbers = Leaf::input(Column::new(Values::I64(&values)), 3);
        let fields: Vec<crate::compiled::leaf::Field<'_>> = vec![
            (Symbol::from("count"), numbers, Rc::from([7])),
            (Symbol::from("target"), handles.clone(), Rc::from([7])),
            (Symbol::from("more.alias"), handles, Rc::from([7])),
        ];
        let records = Records::new(2, vec![0, 2, 3], vec![3], fields, None);
        let list = Leaf::Records(Rc::new(records));
        // Warm the dense cache before taking either independent snapshot.
        assert_eq!(
            list.materialize_column().variable(1).to_value()[0]["target"]["x"],
            1
        );
        let nested = List::leaf(list.clone(), Rc::from([0, 1, 2]), Rc::from([3]));
        let data = Data::from_fields(
            2,
            vec![
                ("items".into(), list),
                ("nested".into(), nested),
                ("alias".into(), Leaf::Any(vec![original.clone(); 2].into())),
            ],
        );
        inspect::record_columns();
        let frozen = data.snapshot();
        let output = publish(data);
        let events = inspect::columns();
        assert!(
            events.contains(&Domain("output containers copied", 2)),
            "{events:?}"
        );
        assert!(
            events.contains(&Domain("snapshot containers copied", 4)),
            "{events:?}"
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, Domain("record item objects" | "list dense records", _))));
        assert!(matches!(&frozen.fields[0].1, Leaf::Records(_)));
        let records = output.columns[0].1.records().unwrap();
        let Values::I64(buffer) = records.fields[0].1.values else {
            panic!("lost primitive")
        };
        assert!(std::ptr::eq(buffer, values.as_slice()));
        let target = records.fields[1].1.variable(0);
        target.dot_insert("x", json!(7).into());
        assert_eq!(target.to_value(), json!({"x":7}));
        assert_eq!(
            records.fields[2].1.variable(1).to_value(),
            json!({"alias":{"x":7}})
        );
        assert_eq!(records.fields[1].1.variable(2).to_value(), json!({"x":1}));
        assert_eq!(output.row(0).to_value()["nested"][0][1]["target"]["x"], 7);
        assert_eq!(output.columns[2].1.get(0).to_value()["x"], 7);
        assert_eq!(
            output.columns[0].1.column().variable(1).to_value()[0]["target"]["x"],
            1
        );
        assert_eq!(original.to_value()["x"], 1);
        original.dot_insert("x", json!(11).into());
        assert_eq!(
            frozen.materialize_row(0).to_value()["items"][0]["target"]["x"],
            1
        );
        assert_eq!(output.row(1).to_value()["alias"]["x"], 1);
    }

    #[test]
    fn empty_selections_do_not_publish_unselected_backing_handles() {
        let hidden = [Variable::from(json!({"x":1}))];
        let list = Column::with_validity(
            Values::List {
                offsets: &[0, 1, 1],
                child: Dictionary::Any(&hidden),
            },
            &[2],
            0,
        );
        let coded = Values::Dict {
            keys: &[0, 1],
            values: Dictionary::Column(&list),
        };
        for (column, first) in [
            (list, json!({})),
            (Column::with_validity(coded, &[2], 0), json!({})),
            // A valid reference to a null list is an explicit null.
            (Column::new(coded), json!({"items":null})),
        ] {
            let output = publish(Data::one("items".into(), Leaf::input(column, 2)));
            assert_eq!(output.row(0).to_value(), first);
            assert_eq!(output.row(1).to_value(), json!({"items":[]}));
            let Values::Any(cells) = output.columns[0].1.column().values else {
                panic!("exposed the source list or dictionary");
            };
            assert_eq!(cells.len(), 2);
            assert_eq!(cells[0], Variable::Null);
            assert_eq!(cells[1].to_value(), json!([]));
        }

        let field = Leaf::input(Column::new(Values::Any(&hidden)), 1);
        let records = Records::new(
            2,
            vec![0, 1, 1],
            vec![3],
            vec![(Symbol::from("item"), field, Rc::from([1]))],
            None,
        );
        let picked = Leaf::Records(Rc::new(records)).pick(&Rc::from([1]));
        let _ = picked.records().unwrap();
        let output = publish(Data::one("items".into(), picked));
        let compact = output.columns[0].1.records().unwrap();
        assert_eq!(compact.offsets, [0, 0]);
        assert!(matches!(compact.fields[0].1.values, Values::Any(cells) if cells.is_empty()));
    }

    #[test]
    fn repeated_positions_never_publish_a_cached_list_shell_twice() {
        let child = Leaf::input(Column::new(Values::I64(&[1])), 1);
        let list = List::leaf(child, Rc::from([0, 1]), Rc::from([1]));
        let _ = list.materialize_column();
        let picked = Leaf::masked(list.clone(), &Rc::from([1])).pick(&Rc::from([0, 0]));
        let stitched = Leaf::stitched(vec![list], Rc::from([(0, 0), (0, 0)]));
        for leaf in [picked, stitched] {
            inspect::record_columns();
            let output = publish(Data::one("items".into(), leaf));
            assert!(inspect::columns().is_empty());
            let column = output.columns[0].1.column();
            column.variable(0).as_array().unwrap().borrow_mut().clear();
            assert_eq!(column.variable(1).to_value(), json!([1]));
            assert_eq!(output.columns[0].1.get(1).to_value(), json!([1]));
        }
    }

    #[test]
    fn irregular_nested_dictionary_lists_keep_aliases_after_mixed_tile_scatter() {
        let shared = Variable::from(json!({"x":1}));
        let cells = [shared.clone()];
        let base = Column::new(Values::Any(&cells));
        let fields = [("a.b", base)];
        let record = Column::new(Values::Struct {
            fields: &fields,
            len: 1,
        });
        let list = Column::new(Values::List {
            offsets: &[0, 2],
            child: Dictionary::Column(&record),
        });
        let repeated = Leaf::input(
            Column::new(Values::Dict {
                keys: &[0, 0, -1],
                values: Dictionary::Column(&list),
            }),
            3,
        );
        let data = Data::from_fields(
            3,
            vec![
                ("items".into(), repeated),
                ("base".into(), Leaf::Any(vec![shared.clone(); 3].into())),
            ],
        );
        let mixed = ColumnarOutput::concatenate(vec![
            publish(data.clone()),
            publish(Data::one(
                "different".into(),
                Leaf::Any(Rc::from([shared.clone()])),
            )),
            publish(data),
        ]);
        let first = mixed.columns[0].1.column().variable(0);
        let item = first.as_array().unwrap().borrow()[0].clone();
        item.as_object()
            .unwrap()
            .borrow()
            .get_str("a.b")
            .unwrap()
            .dot_insert("x", json!(99).into());
        assert_eq!(mixed.row(0).to_value()["base"]["x"], 99);
        assert_eq!(mixed.row(0).to_value()["items"][1], json!({"a.b":null}));
        assert_eq!(mixed.row(1).to_value()["base"]["x"], 1);
        assert_eq!(mixed.row(2).to_value()["items"], json!(null));
        assert_eq!(mixed.row(3).to_value()["different"]["x"], 1);
        assert_eq!(mixed.row(4).to_value()["items"][0]["a.b"]["x"], 1);
        assert_eq!(shared.to_value(), json!({"x":1}));
    }
}
