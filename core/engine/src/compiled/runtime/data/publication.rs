//! A Column is a public capability. Even a validity mask cannot hide a
//! borrowed Variable from a caller inspecting the underlying Values::Any.
//! Establish ownership before exporting a row, column or record view, or
//! retaining mutable operands for a later trace reader.
use super::super::observation::movement;
use super::super::Domain;
use super::{contains_handles, detach, masked, Copies, Data, Leaf, Rc, Variable};
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, List, Records};
use std::ops::Range;
use zen_types::path::DotPath;

#[derive(Clone, Copy)]
enum Destination {
    Output,
    Snapshot,
    Observation,
    History,
}

// Visit only physical leaves with mutable payloads. All positions reached
// through one outer row, even through nested lists, share a single memo.
// Changing a leaf also discards caches containing the original handles.
enum Transfer<'a> {
    Buffer(Leaf<'a>),
    Selected(Vec<Variable>, Option<Vec<u64>>, Option<Box<Overlay<'a>>>),
    Records(Rc<Records<'a>>, Vec<(usize, Self)>),
    List(Rc<[i32]>, Rc<[u64]>, Box<Self>),
    Object(Box<Data<'a>>, Vec<(usize, Self)>),
}

// A sparse write can leave a structural source and explicit handles in the
// same column. Keep that source intact. Only mutable rows need an owned
// value in the new overlay, still using their outer request's memo.
struct Overlay<'a> {
    borrowed: Vec<Leaf<'a>>,
    locations: Vec<(usize, usize)>,
}

impl<'a> Overlay<'a> {
    fn bind(leaf: &Leaf<'a>, hidden: &[&str]) -> Option<(Self, usize)> {
        if !leaf.reconstructs_object() {
            return None;
        }
        // Ordinary native structs can also have one mutable descendant
        // among otherwise typed rows, including when the writer never ran.
        let (sources, positions) = match leaf {
            Leaf::Stitched(stitch) => {
                let (sources, positions) = stitch.parts();
                (sources, Some(positions))
            }
            _ => (std::slice::from_ref(leaf), None),
        };
        let mut borrowed = Vec::new();
        let pieces: Vec<_> = sources
            .iter()
            .map(|source| {
                let dynamic = contains_handles(source);
                if (!dynamic || source.reconstructs_object())
                    && (hidden.is_empty() || !source.holds_key(hidden))
                {
                    borrowed.push(source.clone());
                    Some((borrowed.len() - 1, dynamic))
                } else {
                    None
                }
            })
            .collect();
        if borrowed.is_empty() {
            return None;
        }
        let mut copied = 0;
        let locations = (0..leaf.len())
            .map(|row| {
                let (piece, at) = positions.map_or((0, row), |indices| indices[row]);
                if let Some((source, dynamic)) = pieces[piece] {
                    if !dynamic || !super::super::identity::stores_handle(&borrowed[source], at) {
                        return (source, at);
                    }
                }
                copied += 1;
                (borrowed.len(), copied - 1)
            })
            .collect();
        (copied < leaf.len()).then_some((
            Self {
                borrowed,
                locations,
            },
            copied,
        ))
    }

    fn finish(mut self, owned: Leaf<'a>) -> Leaf<'a> {
        self.borrowed.push(owned);
        Leaf::stitched(self.borrowed, self.locations.into())
    }
}

impl<'a> Transfer<'a> {
    fn bind(
        leaf: &Leaf<'a>,
        rows: usize,
        hidden: &[&str],
        destination: Destination,
    ) -> Option<Self> {
        // A physical tail beyond the enclosing list is not an additional
        // request. Never export it unvisited, even behind a presence mask.
        let len = leaf.len();
        if len != rows {
            let live = |i| i < len && leaf.present_at(i);
            let present = Bits::of(rows, live);
            let values = (0..rows)
                .map(|i| {
                    if live(i) {
                        leaf.materialize(i)
                    } else {
                        Variable::Null
                    }
                })
                .collect();
            return Some(Self::Selected(values, Some(present), None));
        }
        let mutable = || match (destination, leaf) {
            (Destination::Observation, Leaf::Picked(_)) => {
                super::super::identity::selected_handles(leaf)
            }
            _ => contains_handles(leaf),
        };
        match leaf {
            Leaf::Object(object)
                if matches!(destination, Destination::History)
                    || matches!(destination, Destination::Output)
                        && !hidden.is_empty()
                        && object.fields().any(|(name, _)| {
                            hidden.contains(&DotPath::unescape(super::head(name)).as_ref())
                        }) =>
            {
                // Never descend into hidden parent history. A hidden key
                // below a dotted parent can also be its only evidence of
                // presence, so retain the established cleaning rule there.
                let mut data = object.snapshot().clone();
                let keep =
                    |path: &str| !hidden.contains(&DotPath::unescape(super::head(path)).as_ref());
                let before = data.fields.len();
                if !hidden.is_empty() {
                    data.fields.retain(|(path, _)| keep(path));
                    if let Some(order) = &mut data.order {
                        order.retain(|(path, _)| keep(path));
                    }
                    if data.fields.iter().any(|(path, _)| {
                        path.split('.')
                            .skip(1)
                            .any(|key| hidden.contains(&DotPath::unescape(key).as_ref()))
                    }) {
                        return Some(Self::selected(leaf, None));
                    }
                    Census::domain(
                        "record hidden fields removed",
                        before - data.fields.len(),
                        0,
                    );
                }
                let changes: Vec<_> = data
                    .fields
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, (_, field))| {
                        Some((slot, Self::bind(field, rows, hidden, destination)?))
                    })
                    .collect();
                (before != data.fields.len() || !changes.is_empty())
                    .then(|| Self::Object(Box::new(data), changes))
            }
            Leaf::Records(records) => {
                // A hidden physical member can be the only evidence of an
                // empty parent. Keep the established row cleaning rule here.
                if records.offsets().first() != Some(&0)
                    || !hidden.is_empty()
                        && records.fields().iter().any(|(key, _, _)| {
                            key.as_str()
                                .split('.')
                                .any(|k| hidden.contains(&DotPath::unescape(k).as_ref()))
                        })
                {
                    return Some(Self::selected(leaf, None));
                }
                let fields: Vec<_> = records
                    .fields()
                    .iter()
                    .enumerate()
                    .filter_map(|(i, (_, value, _))| {
                        Some((i, Self::bind(value, records.count(), hidden, destination)?))
                    })
                    .collect();
                (!fields.is_empty()).then(|| Self::Records(records.clone(), fields))
            }
            Leaf::List(list) => {
                if list.offsets.first() != Some(&0) {
                    return Some(Self::selected(leaf, None));
                }
                let count = list.offsets[rows] as usize;
                let child = Self::bind(&list.child, count, hidden, destination)?;
                Some(Self::List(
                    list.offsets.clone(),
                    list.valid.clone(),
                    Box::new(child),
                ))
            }
            Leaf::Dated(dated) => Self::bind(dated.dense(), rows, hidden, destination),
            // A sparse frozen result owns only its selected positions.
            // Inspect those origins before asking for a dense date column
            // or scanning dynamic cells elsewhere in a shared buffer.
            Leaf::Picked(_)
                if matches!(destination, Destination::Observation) && leaf.has_dating() =>
            {
                Some(Self::selected(leaf, None))
            }
            _ if leaf.scalar() => None,
            // Never search through dynamic history. Detachment below drops
            // hidden keys before processing their values. Structural native
            // keys also need cleaning when there are no mutable handles.
            _ if !mutable() && (hidden.is_empty() || !leaf.holds_key(hidden)) => None,
            Leaf::Any(_) | Leaf::Typed(_)
                if matches!(destination, Destination::Output) && leaf.stable_cells() =>
            {
                Some(Self::Buffer(leaf.clone()))
            }
            _ => {
                // Use compact item coordinates for repeated selections.
                // Binding the original record would isolate by source row.
                if let Some(records) = leaf.records() {
                    return Self::bind(&Leaf::Records(records), rows, hidden, destination);
                }
                if let Some(overlay) = Overlay::bind(leaf, hidden) {
                    return Some(Self::selected(leaf, Some(overlay)));
                }
                match Domain::transfer_list(leaf) {
                    Some(list) => Self::bind(&list, rows, hidden, destination),
                    None => Some(Self::selected(leaf, None)),
                }
            }
        }
    }

    // Always seal a selection in logical coordinates. A repeated position
    // has a handle per occurrence and unselected backing cells are absent.
    // A sparse overlay keeps structural cells in their original columns.
    fn selected(leaf: &Leaf<'a>, overlay: Option<(Overlay<'a>, usize)>) -> Self {
        let present = leaf.presence(leaf.len());
        let (values, overlay) = match overlay {
            Some((overlay, count)) => {
                let mut values = Vec::with_capacity(count);
                for (i, &(piece, _)) in overlay.locations.iter().enumerate() {
                    if piece == overlay.borrowed.len() {
                        values.push(leaf.materialize(i));
                    }
                }
                (values, Some(Box::new(overlay)))
            }
            None => ((0..leaf.len()).map(|i| leaf.materialize(i)).collect(), None),
        };
        Self::Selected(values, present, overlay)
    }

    // Release the physical sources and their caches before isolating the
    // first request. Another field can own the last reference to a result.
    fn consume(&mut self, empty: &Leaf<'a>) {
        match self {
            Self::Object(data, fields) => {
                for (slot, field) in fields {
                    *data.fields.leaf_mut(*slot) = empty.clone();
                    field.consume(empty);
                }
            }
            Self::Records(records, fields) => {
                if let Some(records) = Rc::get_mut(records) {
                    records.release_payloads(fields.iter().map(|(slot, _)| *slot), empty);
                }
                for (_, field) in fields {
                    field.consume(empty);
                }
            }
            Self::List(_, _, child) => child.consume(empty),
            Self::Buffer(source) => {
                if source.unique_cells().is_none() {
                    *self = Self::selected(source, None);
                }
            }
            Self::Selected(..) => {}
        }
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
            Self::Object(_, fields) => {
                for (_, field) in fields {
                    field.append(rows.clone(), request, unchanged);
                }
            }
            Self::Records(records, fields) => {
                let items = children(records.offsets());
                for (_, field) in fields {
                    field.append(items.clone(), request, unchanged);
                }
            }
            Self::List(offsets, _, child) => child.append(children(offsets), request, unchanged),
            Self::Buffer(leaf) => {
                let cells = leaf.unique_cells().expect("exclusive output buffer");
                for value in &mut cells[rows] {
                    request.isolate(value);
                }
            }
            Self::Selected(values, _, overlay) => {
                for i in rows {
                    let at = if let Some(overlay) = overlay.as_ref() {
                        let (piece, at) = overlay.locations[i];
                        if piece < overlay.borrowed.len() {
                            continue;
                        }
                        at
                    } else {
                        i
                    };
                    let value = &mut values[at];
                    *value = project(i, std::mem::replace(value, Variable::Null));
                    request.isolate(value);
                }
            }
        }
    }

    fn finish(self, destination: Destination) -> Leaf<'a> {
        match self {
            Self::Object(mut data, fields) => {
                for (slot, change) in fields {
                    *data.fields.leaf_mut(slot) = change.finish(destination);
                }
                super::Object::record(*data)
            }
            Self::Buffer(leaf) => {
                Census::domain("output cells transferred", leaf.len(), 0);
                leaf
            }
            Self::Selected(values, present, overlay) => {
                let count = values.len();
                let width = size_of::<Variable>();
                match destination {
                    Destination::Output => Census::domain("output cells adapted", count, width),
                    Destination::Snapshot => Census::domain("snapshot cells adapted", count, width),
                    Destination::Observation => movement("trace frozen cells", count, width),
                    Destination::History => Census::domain("history detached cells", count, width),
                }
                Self::assembled(values, present, overlay)
            }
            Self::List(offsets, valid, child) => {
                List::leaf(child.finish(destination), offsets, valid)
            }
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

    fn assembled(
        values: Vec<Variable>,
        present: Option<Vec<u64>>,
        overlay: Option<Box<Overlay<'a>>>,
    ) -> Leaf<'a> {
        let output = Leaf::Any(values.into());
        let output = match overlay {
            Some(overlay) => overlay.finish(output),
            None => output,
        };
        match present {
            Some(bits) => masked(output, bits),
            None => output,
        }
    }
}

fn unchanged(_: usize, value: Variable) -> Variable {
    value
}

struct Request<'h> {
    hidden: &'h [&'h str],
    copies: Copies,
    transferred: usize,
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
                    self.transferred += 1;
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
                    self.transferred += 1;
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
        // detach pins the original in copies.shared. A second occurrence
        // cannot appear exclusive after the first occurrence is replaced.
        *value = detach(value, &mut self.copies, self.hidden);
    }
}

fn report(rows: usize, containers: usize, slots: usize, transferred: usize) {
    if transferred != 0 {
        Census::domain("output containers transferred", transferred, 0);
    }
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
    // Row reconstruction creates fresh shells for native records and
    // lists. A tree with no stored handles and no hidden keys needs no
    // second traversal after the caller has built those shells.
    pub(crate) fn requires_isolation(&self, hidden: &[&str]) -> bool {
        self.fields.iter().any(|(path, leaf)| {
            path.split('.')
                .any(|k| hidden.contains(&DotPath::unescape(k).as_ref()))
                || !leaf.scalar() && (contains_handles(leaf) || leaf.holds_key(hidden))
        })
    }

    pub(crate) fn isolate_rows<E>(values: &mut [Result<Variable, E>], hidden: &[&str]) {
        Destination::Output.copy_rows(values.len(), hidden, |row, request| {
            if let Ok(value) = &mut values[row] {
                request.isolate(value);
            }
        });
    }

    pub(crate) fn public_value(mut value: Variable, hidden: &[&str]) -> Variable {
        let mut request = Request {
            hidden,
            copies: Copies::default(),
            transferred: 0,
        };
        request.isolate(&mut value);
        report(
            1,
            request.copies.containers,
            request.copies.slots,
            request.transferred,
        );
        value
    }

    pub(crate) fn snapshot(&self) -> Self {
        let mut snapshot = self.clone();
        snapshot.transfer(&[], Destination::Snapshot);
        snapshot
    }

    // An escaping read must not share any stored handle with a future
    // writer. Isolate the actual mutable fields with the same per-request
    // memo, retaining the immutable shell and every typed sibling.
    pub(in crate::compiled::runtime) fn private_history(mut self) -> Self {
        if !self
            .fields
            .iter()
            .any(|(_, field)| matches!(field, Leaf::Object(_)))
        {
            return self.private();
        }
        if self.fields.iter().any(|(_, field)| contains_handles(field)) {
            self.transfer(&[], Destination::History);
        }
        self
    }

    pub(crate) fn isolate_output(&mut self, hidden: &[&str]) {
        self.transfer(hidden, Destination::Output);
    }

    fn transfer(&mut self, hidden: &[&str], destination: Destination) {
        let mut work: Vec<_> = self
            .fields
            .iter()
            .enumerate()
            .filter_map(|(i, (_, leaf))| {
                Some((i, Transfer::bind(leaf, self.rows, hidden, destination)?))
            })
            .collect();
        if work.is_empty() {
            return;
        }
        if matches!(destination, Destination::Output) {
            let empty = Leaf::nulls(0);
            for (i, _) in &work {
                *self.fields.leaf_mut(*i) = empty.clone();
            }
            for (_, transfer) in &mut work {
                transfer.consume(&empty);
            }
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
        let Some(mut transfer) = Transfer::bind(self, self.len(), &[], Destination::Observation)
        else {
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
            transferred: 0,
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
        match self {
            Destination::Output => report(rows, containers, slots, request.transferred),
            _ if containers == 0 => {}
            Destination::History => {
                Census::domain("history copied slots", slots, size_of::<Variable>())
            }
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
    fn unique_dynamic_buffers_and_nested_cache_payloads_transfer_in_place() {
        use crate::compiled::leaf::Array;
        for typed in [false, true] {
            let fresh = Variable::from(json!({"v":[{"x":7,"$nodes":{"history":1}}]}));
            let root = Rc::as_ptr(&fresh.as_object().unwrap());
            let array = Rc::as_ptr(&fresh.dot("v").unwrap().as_array().unwrap());
            let field = if typed {
                Leaf::typed(Array::from_values(vec![fresh]))
            } else {
                Leaf::Any(Rc::from([fresh]))
            };
            let Values::Any(before) = field.materialize_column().values else {
                panic!()
            };
            let buffer = before.as_ptr();
            let fields = vec![(Symbol::from("z.value"), field, Rc::<[u64]>::from([1]))];
            let records =
                Records::new(1, vec![0, 1], vec![1], fields.clone(), None).with_order(Some(fields));
            let items = Leaf::Records(Rc::new(records));
            let _ = items.materialize_column();
            let lists = List::leaf(items, Rc::from([0, 1]), Rc::from([1]));
            let _ = lists.materialize_column();
            inspect::record_columns();
            let out = publish(Data::one("items".into(), lists));
            let events = inspect::columns();
            assert!(
                events.contains(&Domain("output cells transferred", 1)),
                "{events:?}"
            );
            assert!(
                events.contains(&Domain("output containers transferred", 3)),
                "{events:?}"
            );
            assert!(
                !events.iter().any(|e| matches!(
                    e,
                    Domain(
                        "output containers copied" | "output cells adapted" | "record item objects",
                        _
                    )
                )),
                "{events:?}"
            );
            let Leaf::List(list) = &out.columns[0].1 .0 else {
                panic!()
            };
            let Leaf::Records(records) = &list.child else {
                panic!()
            };
            for field in [records.fields(), records.ordered_fields()] {
                let Values::Any(cells) = field[0].1.materialize_column().values else {
                    panic!()
                };
                assert_eq!(cells.as_ptr(), buffer);
                assert_eq!(Rc::as_ptr(&cells[0].as_object().unwrap()), root);
                assert_eq!(
                    Rc::as_ptr(&cells[0].dot("v").unwrap().as_array().unwrap()),
                    array
                );
            }
            assert_eq!(
                out.row(0).to_value(),
                json!({"items":[[{"z":{"value":{"v":[{"x":7}]}}}]]})
            );
        }
    }

    #[test]
    fn consumption_pins_the_first_copy_across_nested_aliases_in_either_order() {
        for reversed in [false, true] {
            let head = Variable::from(json!({"n":1}));
            let all = Variable::from_array(vec![head.clone(), Variable::from(json!({"n":2}))]);
            let array = Rc::as_ptr(&all.as_array().unwrap());
            let mut fields = vec![
                ("all".into(), Leaf::Any(Rc::from([all]))),
                ("head".into(), Leaf::Any(Rc::from([head]))),
            ];
            if reversed {
                fields.reverse();
            }
            inspect::record_columns();
            let output = publish(Data::from_fields(1, fields));
            let events = inspect::columns();
            assert!(
                events.contains(&Domain("output containers copied", 1)),
                "{events:?}"
            );
            assert!(
                events.contains(&Domain("output containers transferred", 2)),
                "{events:?}"
            );
            let row = output.row(0);
            let items = row.dot("all").unwrap().as_array().unwrap();
            assert_eq!(Rc::as_ptr(&items), array);
            let first = items.borrow()[0].as_object().unwrap();
            assert!(Rc::ptr_eq(
                &first,
                &row.dot("head").unwrap().as_object().unwrap()
            ));
            row.dot_insert("head.n", json!(19).into());
            assert_eq!(output.row(0).to_value()["all"][0]["n"], 19);
        }
    }

    #[test]
    fn physical_record_masks_cannot_export_a_borrowed_child_or_a_surplus_tail() {
        let input = Variable::from(json!({"n":7,"$nodes":{"secret":8}}));
        let cells = Leaf::Any(Rc::from([input.clone(), input.clone(), input.clone()]));
        let records = Records::new(
            2,
            vec![0, 1, 2],
            vec![1],
            vec![(Symbol::from("value"), cells, Rc::from([1]))],
            None,
        );
        let result = publish(Data::one("items".into(), Leaf::Records(Rc::new(records))));
        let view = result.columns[0].1.records().unwrap();
        let Values::Any(values) = view.fields[0].1.values else {
            panic!()
        };
        assert_eq!(values.len(), 2);
        assert_eq!(values[1].to_value(), json!({"n":7}));
        values[1].dot_insert("n", json!(99).into());
        assert_eq!(values[0].to_value(), json!({"n":7}));
        assert_eq!(result.row(1).to_value(), json!({}));
        assert_eq!(input.to_value(), json!({"n":7,"$nodes":{"secret":8}}));
    }

    #[test]
    fn selections_seal_masked_positions_and_cross_request_aliases() {
        let hidden = Variable::from(json!({"secret":7}));
        let kept = Variable::from(json!({"v":5}));
        let mask = Leaf::masked(
            Leaf::Any(Rc::from([kept.clone(), hidden.clone()])),
            &Rc::from([1]),
        );
        let repeated = mask.pick(&Rc::from([0, 1, 0]));
        let sparse = Leaf::scattered(
            Leaf::Any(Rc::from([kept.clone(), kept.clone()])),
            Rc::from([0, 2]),
            3,
        );
        let stitched = Leaf::stitched(vec![mask], Rc::from([(0, 0), (0, 1), (0, 0)]));
        let output = publish(Data::from_fields(
            3,
            vec![
                ("a".into(), repeated),
                ("b".into(), sparse),
                ("c".into(), stitched),
            ],
        ));
        for (_, column) in &output.columns {
            let Values::Any(cells) = column.column().values else {
                panic!()
            };
            assert_eq!(cells.len(), 3);
            assert_eq!(cells[1], Variable::Null);
        }
        output.columns[0].1.get(0).dot_insert("v", json!(9).into());
        for (_, column) in &output.columns {
            assert_eq!(column.get(0).to_value()["v"], 9);
            assert_eq!(column.get(2).to_value()["v"], 5);
        }
        assert_eq!(kept.to_value(), json!({"v":5}));
        assert_eq!(hidden.to_value(), json!({"secret":7}));
    }

    #[test]
    fn structural_receivers_keep_picks_and_trace_snapshots_independent() {
        use super::super::Object;
        use crate::compiled::leaf::Shape;
        let numbers = Leaf::input(Column::new(Values::I64(&[4, 5])), 2);
        let typed = Object::structural(Data::from_fields(
            2,
            vec![
                ("nested.code".into(), numbers.clone()),
                ("n".into(), numbers),
            ],
        ));
        let Leaf::Object(object) = &typed else {
            panic!("expected structural receiver")
        };
        inspect::record_columns();
        for row in [0, 1, 0] {
            assert_eq!(object.shape(row, "nested"), Shape::Object);
            assert_eq!(
                object.member(row, "nested").unwrap().to_value()["code"],
                row + 4
            );
            assert_eq!(
                object.member(row, "nested.code").unwrap().to_value(),
                row + 4
            );
        }
        let events = inspect::columns();
        assert_eq!(
            events
                .iter()
                .filter(|e| **e == Domain("record fields bound", 1))
                .count(),
            1
        );
        // Warm the cache, then mutate its shell. Neither the gathered
        // column nor a second occurrence of the same row can share it.
        typed
            .materialize_column()
            .variable(0)
            .dot_insert("n", json!(90).into());
        let picked = typed.pick(&Rc::from([0, 0, 1]));
        let dense = picked.materialize_column();
        assert_eq!(dense.variable(0).to_value()["n"], 4);
        dense.variable(0).dot_insert("n", json!(91).into());
        assert_eq!(dense.variable(1).to_value()["n"], 4);
        let changed = Variable::from(json!({"n":6}));
        let overlay = Leaf::stitched(
            vec![typed, Leaf::Any(Rc::from([changed.clone()]))],
            Rc::from([(0, 0), (1, 0), (0, 1)]),
        );
        inspect::record_columns();
        let frozen = overlay.freeze_with(|_, value| value);
        let out = publish(Data::one("target".into(), overlay));
        let events = inspect::columns();
        assert!(
            events.contains(&Domain("output cells adapted", 1)),
            "{events:?}"
        );
        assert!(
            events.contains(&Domain("output containers copied", 1)),
            "{events:?}"
        );
        changed.dot_insert("n", json!(92).into());
        let public = out.columns[0].1.column();
        assert_eq!(public.variable(1).to_value()["n"], 6);
        public.variable(1).dot_insert("n", json!(93).into());
        public.variable(0).dot_insert("n", json!(94).into());
        for (row, expected) in [4, 6, 5].into_iter().enumerate() {
            assert_eq!(frozen.materialize(row).to_value()["n"], expected);
            assert_eq!(
                frozen.materialize_column().variable(row).to_value()["n"],
                expected
            );
        }
        assert_eq!(out.row(2).to_value()["target"]["n"], 5);
        assert_eq!(changed.to_value()["n"], 92);
    }

    #[test]
    fn one_stored_descendant_leaves_other_rows_structural() {
        use super::super::Object;
        let alias = Variable::from(json!({"x":1}));
        let mut cells = vec![Variable::Null; 1024];
        cells[65] = alias.clone();
        let dynamic = Column::new(Values::Any(&cells));
        let fields = [("a", dynamic), ("b", dynamic)];
        for native in [false, true] {
            inspect::record_columns();
            let target = if native {
                Leaf::input(
                    Column::new(Values::Struct {
                        fields: &fields,
                        len: 1024,
                    }),
                    1024,
                )
            } else {
                let field = Leaf::input(dynamic, 1024);
                Object::structural(Data::from_fields(
                    1024,
                    vec![("a".into(), field.clone()), ("b".into(), field)],
                ))
            };
            let untouched = publish(Data::one("target".into(), target.clone()));
            let log = inspect::columns();
            assert!(log.contains(&Domain("output cells adapted", 1)), "{log:?}");
            assert_eq!(untouched.row(65).to_value()["target"]["b"]["x"], 1);
            inspect::record_columns();
            let changed = Variable::from(json!({"new":42}));
            let mut positions: Vec<_> = (0..1024).map(|i| (0, i)).collect();
            positions[400] = (1, 0);
            let overlay = Leaf::stitched(
                vec![target, Leaf::Any(Rc::from([changed]))],
                positions.into(),
            );
            let out = publish(Data::one("target".into(), overlay));
            let log = inspect::columns();
            assert!(log.contains(&Domain("output cells adapted", 2)), "{log:?}");
            // The two source aliases require one common copy. The selected
            // record shell and the writer's fresh result pass through.
            assert!(
                log.contains(&Domain("output containers copied", 1)),
                "{log:?}"
            );
            assert!(
                log.contains(&Domain("output containers transferred", 2)),
                "{log:?}"
            );
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("record aggregate", _))));
            assert_eq!(out.row(66).to_value()["target"], json!({"a":null,"b":null}));
            assert_eq!(out.row(400).to_value()["target"], json!({"new":42}));
            let record = out.columns[0].1.get(65);
            record.dot_insert("a.x", json!(7).into());
            assert_eq!(record.to_value()["b"]["x"], 7);
            assert_eq!(alias.to_value()["x"], 1);
        }
    }

    #[test]
    fn nullable_structural_receivers_distinguish_null_and_missing() {
        use super::super::Object;
        let mut fields = Data::one(
            "n".into(),
            Leaf::input(Column::with_validity(Values::I64(&[1, 2, 3]), &[3], 0), 3),
        );
        fields.nulls = Some(Rc::from([2]));
        let target = Object::structural(fields);
        let output = publish(Data::one("target".into(), target));
        assert_eq!(output.row(0).to_value(), json!({"target":{"n":1}}));
        assert_eq!(output.row(1).to_value(), json!({"target":null}));
        assert_eq!(output.row(2).to_value(), json!({}));
    }

    #[test]
    fn structural_receivers_isolate_mutable_descendants_and_clean_hidden_members() {
        use super::super::Object;
        let shared = Variable::from(json!({"n":1}));
        let original = Leaf::Any(Rc::from([shared.clone()]));
        let mutable = Object::structural(Data::one("alias".into(), original.clone()));
        assert!(matches!(&mutable, Leaf::Object(_)));
        let out = publish(Data::from_fields(
            1,
            vec![("target".into(), mutable), ("copy".into(), original)],
        ));
        out.columns[1].1.get(0).dot_insert("n", json!(2).into());
        assert_eq!(out.row(0).to_value()["target"]["alias"]["n"], 2);
        assert_eq!(shared.to_value()["n"], 1);

        let hidden = Object::structural(Data::one(
            "$nodes".into(),
            Leaf::input(Column::new(Values::I64(&[1])), 1),
        ));
        let overlay = Leaf::stitched(
            vec![hidden, Leaf::Any(Rc::from([shared]))],
            Rc::from([(0, 0), (1, 0)]),
        );
        let out = publish(Data::one("target".into(), overlay));
        assert_eq!(out.row(0).to_value()["target"], json!({}));
        assert_eq!(out.row(1).to_value()["target"], json!({"n":1}));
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
