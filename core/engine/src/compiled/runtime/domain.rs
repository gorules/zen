//! A map owns the mapping from each compact child row to the row and local
//! index in its immediate caller. Applying this same mapping at each call
//! depth composes selection, zero-length lists, faults and observation.
use super::data::{identity, masked};
use super::{Data, Key};
use crate::compiled::core::list::Spans;
use crate::compiled::leaf::{Bits, Leaf, Records, Store};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(crate) struct Domain<'a> {
    pub items: Data<'a>,
    pub owners: Rc<[usize]>,
    pub ordinals: Vec<(usize, usize)>,
    spans: Spans,
    offsets: Vec<i32>,
    valid: Vec<u64>,
    singles: Vec<u64>,
    // Missing and explicit null singleton receivers have no child. An empty
    // array also has no child, but is valid and must produce an empty array.
    present: Option<Vec<u64>>,
    // An optional receiver of another type is untouched by a named map.
    untouched: Option<Leaf<'a>>,
    staged: Cell<bool>,
    pending: RefCell<Vec<Deferred>>,
}

// A scope can wrap an actual mutable item to inject a parent. A reference
// to that parent reaches the real receiver without necessarily reaching
// the wrapper. Keep that distinction through row selection.
#[derive(Clone, Debug)]
pub(super) struct Tracking {
    name: Key,
    targets: Rc<[Variable]>,
    saved: Rc<RefCell<Vec<Deferred>>>,
}

#[derive(Debug)]
struct Deferred {
    receiver: Variable,
    field: Key,
    value: Option<Variable>,
}

impl Deferred {
    fn swap(mut self) -> Self {
        if let Variable::Object(object) = &self.receiver {
            let mut object = object.borrow_mut();
            self.value = match self.value {
                Some(value) => object.insert_str(&self.field, value),
                None => object.remove_str(&self.field),
            };
        }
        self
    }
}

impl Tracking {
    pub(super) fn pick(&self, rows: &[usize]) -> Self {
        Self {
            name: self.name.clone(),
            targets: rows.iter().map(|&row| self.targets[row].clone()).collect(),
            saved: self.saved.clone(),
        }
    }

    pub(super) fn prepare(&self, row: usize, key: &str, value: &Variable) -> bool {
        if !matches!(value, Variable::Object(_) | Variable::Array(_)) {
            return false;
        }
        let Some(path) = DotPath::tail(key, &self.name) else {
            return false;
        };
        let original = &self.targets[row];
        let Variable::Object(target) = original else {
            return false;
        };
        if !value.reaches_any(&[Rc::as_ptr(target).cast()]) {
            return false;
        }
        // Remember the leaf or the first ancestor that will be created.
        let mut receiver = original.clone();
        let mut fields = path.split('.').peekable();
        while let Some(field) = fields.next() {
            let Variable::Object(object) = &receiver else {
                break;
            };
            let prior = object.borrow().get_str(field).cloned();
            match prior {
                Some(next) if fields.peek().is_some() => receiver = next,
                value => {
                    self.saved.borrow_mut().push(Deferred {
                        receiver,
                        field: Key::from(field),
                        value,
                    });
                    break;
                }
            }
        }
        true
    }
}

struct Lists<'a> {
    children: Data<'a>,
    ranges: Vec<Option<(usize, usize)>>,
}

impl<'a> Lists<'a> {
    fn native(column: Column<'a>, rows: impl Iterator<Item = usize>) -> Option<Self> {
        let child = column.items()?.resolved();
        let children = match child.values {
            Values::Struct { fields, len } => {
                let alive = child.validity.map(|(bits, at)| Bits::window(bits, at, len));
                let fields = fields
                    .iter()
                    .map(|(key, field)| {
                        let leaf = Leaf::input(*field, len);
                        let leaf = match &alive {
                            Some(bits) => masked(leaf, bits.clone()),
                            None => leaf,
                        };
                        (Key::from(DotPath::escape(key).as_ref()), leaf)
                    })
                    .collect();
                let mut data = Data::from_fields(len, fields);
                data.nulls = alive.and_then(|bits| {
                    (!Bits::full(&bits, 0, len))
                        .then(|| Bits::of(len, |row| !Bits::get(&bits, row)).into())
                });
                data
            }
            _ => Data::one(Key::from(""), Leaf::input(child, child.len())),
        };
        let ranges = rows
            .map(|row| {
                let (start, end) = column.range(row).or_else(|| {
                    (matches!(column.values, Values::List { .. }) && column.valid(row))
                        .then_some((0, 0))
                })?;
                Some((start.min(children.rows), end.min(children.rows)))
            })
            .collect();
        Some(Self { children, ranges })
    }

    fn packed(records: &Records<'a>, rows: impl Iterator<Item = usize>) -> Self {
        let count = records.count();
        let fields = records
            .fields()
            .iter()
            .map(|(name, leaf, mask)| {
                (
                    Key::from(DotPath::escape(name.as_str()).as_ref()),
                    if Bits::full(mask, 0, count) {
                        leaf.clone()
                    } else {
                        Leaf::masked(leaf.clone(), mask)
                    },
                )
            })
            .collect();
        let mut children = Data::from_fields(count, fields);
        if !std::ptr::eq(records.fields(), records.ordered_fields()) {
            children.order = Some(
                records
                    .ordered_fields()
                    .iter()
                    .map(|(key, _, mask)| {
                        (
                            Key::from(DotPath::escape(key.as_str()).as_ref()),
                            mask.clone(),
                        )
                    })
                    .collect(),
            );
        }
        children.nulls = records
            .items()
            .map(|mask| Bits::of(count, |row| !Bits::get(&mask, row)).into());
        let ranges = rows.map(|row| records.range(row)).collect();
        Self { children, ranges }
    }

    fn bind(leaf: &Leaf<'a>) -> Option<Self> {
        Self::selected(leaf, None)
    }

    // Resolve only the spans that reach this operation. A picked list is
    // often a small wave or a sparse arm of a much larger parent domain.
    fn selected(leaf: &Leaf<'a>, selected: Option<&[usize]>) -> Option<Self> {
        let rows = || {
            (0..selected.map_or_else(|| leaf.len(), <[usize]>::len))
                .map(|i| selected.map_or(i, |p| p[i]))
        };
        match leaf {
            Leaf::Input(input) => Self::native(input.column.resolved(), rows()),
            Leaf::Typed(array) => match array.store() {
                Store::List { offsets, child } => {
                    let ranges = rows()
                        .map(|r| {
                            array
                                .valid(r)
                                .then(|| (offsets[r] as usize, offsets[r + 1] as usize))
                        })
                        .collect();
                    Some(Self {
                        children: Data::one("".into(), Leaf::Typed(child.clone())),
                        ranges,
                    })
                }
                _ => None,
            },
            Leaf::Records(records) => Some(Self::packed(records, rows())),
            Leaf::Masked(mask) => {
                let (base, bits) = mask.parts();
                let mut lists = Self::selected(base, selected)?;
                for (row, range) in rows().zip(&mut lists.ranges) {
                    if !Bits::get(bits, row) {
                        *range = None;
                    }
                }
                Some(lists)
            }
            Leaf::Picked(pick) => {
                let (base, picks) = pick.parts();
                match selected {
                    None => Self::selected(base, Some(picks)),
                    Some(indices) => {
                        let combined: Vec<_> = indices.iter().map(|&i| picks[i]).collect();
                        Self::selected(base, Some(&combined))
                    }
                }
            }
            _ => leaf.records().map(|records| Self::packed(&records, rows())),
        }
    }
}

impl<'a> Domain<'a> {
    // Promote only private, unaliased lists. Test ownership before gathering
    // rows, since the gather itself holds another reference to every item.
    // A second reference at any level can observe an in-place write. Keep
    // such receivers in their original form, including repeated members.
    pub(super) fn exclusive_records(parent: &Data<'_>, path: &str) -> bool {
        let Some(mut leaf) = parent
            .fields
            .iter()
            .find(|(key, _)| key.as_ref() == path)
            .map(|(_, leaf)| leaf)
        else {
            return false;
        };
        if let Leaf::Masked(mask) = leaf {
            if Rc::strong_count(mask) != 1 {
                return false;
            }
            leaf = mask.parts().0;
        }
        let Leaf::Any(arrays) = leaf else {
            return false;
        };
        Rc::strong_count(arrays) == 1
            && arrays.iter().all(|array| match array {
                Variable::Null => true,
                Variable::Array(items) if Rc::strong_count(items) == 1 => {
                    items.borrow().iter().all(|item| {
                        let Variable::Object(object) = item else {
                            return false;
                        };
                        Rc::strong_count(object) == 1
                            && object.borrow().iter().all(|(key, v)| {
                                DotPath::plain(key)
                                    && !matches!(v, Variable::Array(_) | Variable::Object(_))
                            })
                    })
                }
                _ => false,
            })
    }

    pub(super) fn singleton(&self, row: usize) -> bool {
        Bits::get(&self.singles, row)
    }

    pub fn open(input: &Data<'a>, path: &str, singleton: bool) -> (Self, Vec<usize>) {
        let rows = input.rows;
        let mut invalid = Vec::new();
        let mut singles = vec![0; rows.div_ceil(64)];
        let mut untouched = None;
        let leaf = input.read(path);
        let present = singleton.then(|| leaf.presence(rows).unwrap_or_else(|| Bits::ones(rows)));
        let (items, spans) = if let Some(source) = Lists::bind(&leaf) {
            let parents: Vec<_> = (0..rows).collect();
            let (spans, picks) = Spans::select(
                &parents,
                source.children.rows,
                |row| source.ranges[row],
                |row| {
                    if !singleton {
                        invalid.push(row);
                    }
                },
            );
            let data = match picks {
                Some(picks) => source.children.pick(&picks),
                None => source.children,
            };
            (data, spans)
        } else {
            // Opaque list cells already hold their item receivers. Borrow the
            // handles so a later member write remains visible to prior aliases.
            let mut spans = Spans::new(rows);
            let mut values = Vec::new();
            for row in 0..rows {
                match leaf.get(row) {
                    Variable::Array(items) => values.extend(items.borrow().iter().cloned()),
                    object @ Variable::Object(_) if singleton => {
                        Bits::on(&mut singles, row);
                        values.push(object);
                    }
                    Variable::Null if singleton => continue,
                    _ if singleton => {
                        untouched.get_or_insert_with(|| leaf.clone());
                        continue;
                    }
                    _ => {
                        invalid.push(row);
                        continue;
                    }
                }
                spans.finish_row(row, values.len());
            }
            (Data::whole(values), spans)
        };
        let ordinals = spans.items();
        let owners = ordinals.iter().map(|&(parent, _)| parent).collect();
        let (offsets, valid) = spans.layout(&vec![false; rows]);
        let domain = Self {
            items,
            owners,
            ordinals,
            spans,
            offsets,
            valid,
            singles,
            present,
            untouched,
            staged: Cell::new(false),
            pending: RefCell::default(),
        };
        (domain, invalid)
    }

    pub(super) fn borrow_records(&mut self) {
        let Some(Leaf::Any(values)) = self.items.root() else {
            return;
        };
        if values.is_empty() || !values.iter().all(Variable::is_object) {
            return;
        }
        let Some(fields) = crate::compiled::shred::Shredder::pack(values) else {
            return;
        };
        if fields.first().is_some_and(|(key, _)| key.is_empty()) {
            return;
        }
        self.items = Data::from_fields(values.len(), fields);
    }

    pub(super) fn allow_empty(&mut self, row: usize) {
        Bits::on(&mut self.valid, row);
        if let Some(present) = &mut self.present {
            Bits::on(present, row);
        }
    }

    pub fn range(&self, parent: usize) -> Range<usize> {
        match (self.offsets.get(parent), self.offsets.get(parent + 1)) {
            (Some(&a), Some(&b)) => a as usize..b as usize,
            _ => 0..0,
        }
    }

    pub fn batches(&self, writes: bool) -> Vec<Range<usize>> {
        if self.items.rows == 0 {
            return Vec::new();
        }
        if !writes
            || self.items.rows == 1
            || self.items.fields.iter().all(|(_, leaf)| leaf.scalar())
        {
            return vec![0..self.items.rows];
        }
        let values: Vec<_> = (0..self.items.rows)
            .map(|row| self.items.row(row))
            .collect();
        self.spans.batches(&values, true).collect()
    }

    // Bind a named item beside the caller fields. Inject a parent reference
    // only where the item does not declare that field, including explicit null.
    pub fn scope(&self, parent: &Data<'a>, name: &str, owner: Option<&(Key, Key)>) -> Data<'a> {
        Self::wrap(parent.pick(&self.owners), self.items.clone(), name, owner)
    }

    pub(super) fn scope_at(
        &self,
        parent: &Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
    ) -> Data<'a> {
        let owners = at.iter().map(|&i| self.owners[i]).collect();
        Self::wrap(parent.pick(&owners), self.items.pick(at), name, owner)
    }

    fn wrap(
        base: Data<'a>,
        mut items: Data<'a>,
        name: &str,
        owner: Option<&(Key, Key)>,
    ) -> Data<'a> {
        let targets: Option<Rc<[Variable]>> = items
            .root()
            .map(|leaf| (0..items.rows).map(|row| leaf.get(row)).collect());
        if let Some((alias, path)) = owner {
            let original = items.read(alias);
            if let Some(mut present) = original.presence(items.rows) {
                // An explicit null element executes just like any other
                // element. Only objects can accept a synthetic owner.
                if let Some(nulls) = &items.nulls {
                    Bits::or(&mut present, nulls);
                }
                if let Some(values) = &targets {
                    for (row, value) in values.iter().enumerate() {
                        if !value.is_object() {
                            Bits::on(&mut present, row);
                        }
                    }
                }
                if Bits::none(&present) {
                    items = items.overlay(alias, &base.project(path));
                } else if !Bits::full(&present, 0, items.rows) {
                    let at: Rc<[usize]> = (0..items.rows)
                        .filter(|&row| !Bits::get(&present, row))
                        .collect();
                    let injected = items
                        .pick(&at)
                        .overlay(alias, &base.project(path).pick(&at));
                    items.scatter(&at, injected);
                }
            }
        }
        let mut scope = base.overlay(name, &items);
        if let Some(targets) = targets {
            scope.tracking = Some(Tracking {
                name: Key::from(name),
                targets,
                saved: Rc::default(),
            });
        }
        scope
    }

    fn strip(
        &self,
        mut data: Data<'a>,
        owner: Option<&(Key, Key)>,
        at: Option<&Rc<[usize]>>,
    ) -> Data<'a> {
        let Some((alias, _)) = owner else { return data };
        let field = match at {
            Some(rows) => self.items.pick(rows).read(alias),
            None => self.items.read(alias),
        };
        let Some(present) = field.presence(data.rows) else {
            return data;
        };
        if Bits::none(&present) {
            return data.without(alias);
        }
        let injected: Rc<[usize]> = (0..data.rows)
            .filter(|&row| !Bits::get(&present, row))
            .collect();
        if !injected.is_empty() {
            let clean = data.pick(&injected).without(alias);
            data.scatter(&injected, clean);
        }
        data
    }

    fn update(&self, index: usize, updated: Variable) -> Variable {
        let Some(originals) = self.items.root() else {
            return updated;
        };
        let target = originals.get(index);
        let (Variable::Object(receiver), Variable::Object(object)) = (&target, &updated) else {
            return updated;
        };
        if !Rc::ptr_eq(receiver, object) {
            let id = Rc::as_ptr(receiver).cast::<()>();
            let replacement = object.borrow().map_values(|v| {
                if matches!(v, Variable::Object(_) | Variable::Array(_)) && v.reaches_any(&[id]) {
                    v.deep_clone()
                } else {
                    v.clone()
                }
            });
            *receiver.borrow_mut() = replacement;
        }
        target
    }

    // An ordered batch commits ordinary writes before the next batch starts.
    // Recursive snapshots were visible to later cells of this batch, but
    // must not appear in the next sibling's copy of the same owner.
    pub fn stage(
        &self,
        name: &str,
        owner: Option<&(Key, Key)>,
        at: &Rc<[usize]>,
        scope: &Data<'a>,
    ) {
        debug_assert_eq!(scope.rows, at.len());
        if self.items.root().is_none() {
            return;
        }
        let written = self.strip(scope.project(name), owner, Some(at));
        for (index, &item) in at.iter().enumerate() {
            self.update(item, written.row(index));
        }
        if let Some(tracking) = &scope.tracking {
            let mut pending = self.pending.borrow_mut();
            let start = pending.len();
            for saved in tracking.saved.borrow_mut().drain(..).rev() {
                pending.push(saved.swap());
            }
            pending[start..].reverse();
        }
        self.staged.set(true);
    }

    pub fn finish(&self, name: &str, owner: Option<&(Key, Key)>, scope: Data<'a>) -> Leaf<'a> {
        if self.staged.get() {
            for field in self.pending.borrow_mut().drain(..) {
                field.swap();
            }
            return self.collect(self.items.clone());
        }
        self.commit(self.strip(scope.project(name), owner, None))
    }

    // Publish an updated item through the private receiver, if it has one.
    // Typed records have no external handles and keep their column layout.
    pub fn commit(&self, output: Data<'a>) -> Leaf<'a> {
        if self.items.root().is_none() {
            return self.collect(output);
        }
        let values = (0..self.items.rows)
            .map(|row| self.update(row, output.row(row)))
            .collect();
        self.collect(Data::whole(values))
    }

    pub fn collect(&self, output: Data<'a>) -> Leaf<'a> {
        debug_assert_eq!(output.rows, self.items.rows);
        let rows = self.offsets.len() - 1;
        if Bits::none(&self.singles)
            && output.root().is_none()
            && self.present.as_ref().is_none_or(|bits| {
                bits.iter()
                    .zip(&self.valid)
                    .all(|(&present, &valid)| (present & !valid) == 0)
            })
        {
            let (fields, order) = output.record_fields();
            let records = Records::new(
                rows,
                self.offsets.clone(),
                self.valid.clone(),
                fields,
                output.nulls,
            )
            .with_order(order);
            return Leaf::Records(Rc::new(records));
        }
        if Bits::full(&self.singles, 0, rows) && identity(rows, &self.owners) {
            return output.read("");
        }
        // Lists with heterogeneous root types or singleton receivers in the
        // same domain have no single struct layout. Only the result cell is
        // assembled here. The body is never re-executed to obtain another layout.
        let values = (0..rows)
            .map(|row| {
                if !Bits::get(&self.valid, row) {
                    return self
                        .untouched
                        .as_ref()
                        .map_or(Variable::Null, |input| input.get(row));
                }
                let range = self.range(row);
                if Bits::get(&self.singles, row) {
                    output.row(range.start)
                } else {
                    Variable::from_array(range.map(|item| output.row(item)).collect())
                }
            })
            .collect();
        let leaf = Leaf::Any(values);
        match &self.present {
            Some(bits) => masked(leaf, bits.clone()),
            None => leaf,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use zen_expression::lane::{Columns, Dictionary};

    #[test]
    fn three_native_levels_compose_noncontiguous_selection_and_empty_ranges() {
        let numbers = [("n", Column::new(Values::I64(&[1, 2, 3])))];
        let number = Column::new(Values::Struct {
            fields: &numbers,
            len: 3,
        });
        let small = [(
            "c",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&number),
            }),
        )];
        let small = Column::new(Values::Struct {
            fields: &small,
            len: 3,
        });
        let large = [(
            "b",
            Column::new(Values::List {
                offsets: &[0, 0, 1, 3],
                child: Dictionary::Column(&small),
            }),
        )];
        let large = Column::new(Values::Struct {
            fields: &large,
            len: 3,
        });
        let input = Columns::new(3).column(
            "a",
            Column::new(Values::List {
                offsets: &[0, 2, 2, 3],
                child: Dictionary::Column(&large),
            }),
        );
        let selected = Data::input(&input).pick(&Rc::from([2, 0, 1]));
        let (a, errors) = Domain::open(&selected, "a", false);
        assert!(errors.is_empty());
        let (b, _) = Domain::open(&a.items, "b", false);
        let (c, _) = Domain::open(&b.items, "c", false);
        assert_eq!(a.ordinals, [(0, 0), (1, 0), (1, 1)]);
        assert_eq!(b.ordinals, [(0, 0), (0, 1), (2, 0)]);
        assert_eq!(c.ordinals, [(1, 0), (2, 0), (2, 1)]);
        let inner = c.collect(c.items.clone());
        assert!(inner.records().is_some());
        let middle = b.collect(Data::one("c".into(), inner));
        let result = a.collect(Data::one("b".into(), middle));
        assert_eq!(result.records().unwrap().offsets(), &[0, 1, 3, 3]);
        for row in 0..3 {
            assert_eq!(result.get(row), selected.read("a").get(row));
        }
    }

    #[test]
    fn heterogeneous_receivers_keep_empty_lists_nulls_and_missing_distinct() {
        let input = Data::whole(vec![
            json!({}).into(),
            json!({"m":null}).into(),
            json!({"m":[]}).into(),
            json!({"m":{"v":1}}).into(),
            json!({"m":[null,2,{}]}).into(),
            json!({"m":3}).into(),
        ]);
        let (members, errors) = Domain::open(&input, "m", true);
        assert!(errors.is_empty());
        assert_eq!(members.range(2), 0..0);
        assert_eq!(members.range(4), 1..4);
        let values = members.collect(members.items.clone());
        assert!(!values.present_at(0));
        assert!(values.present_at(1));
        assert_eq!(values.get(1), Variable::Null);
        assert_eq!(values.get(2).to_value(), json!([]));
        assert_eq!(values.get(3).to_value(), json!({"v":1}));
        assert_eq!(values.get(4).to_value(), json!([null, 2, {}]));
        assert_eq!(values.get(5).to_value(), json!(3));
        let (_, invalid) = Domain::open(&input, "m", false);
        assert_eq!(invalid, vec![0, 1, 3, 5]);
    }

    #[test]
    fn ordered_writes_defer_only_the_back_edge() {
        let source = json!({"group":{"members":[{"n":1},{"n":3}]}});
        let data = Data::whole(vec![source.clone().into()]).private();
        let (domain, _) = Domain::open(&data, "group.members", true);
        let owner = (Key::from("group"), Key::from("group"));
        let scope = domain.scope(&data, "item", Some(&owner));
        for i in 0..2 {
            let indices: Rc<[usize]> = Rc::from([i]);
            let mut active = scope.pick(&indices);
            active.write("item.saved".into(), active.read("item.group"));
            assert_eq!(
                active
                    .read("item.saved.members")
                    .get(0)
                    .as_array()
                    .unwrap()
                    .borrow()
                    .len(),
                2
            );
            active.write(
                "item.ok".into(),
                Leaf::Any(Rc::from([Variable::Bool(true)])),
            );
            domain.stage("item", Some(&owner), &indices, &active);
        }
        let output = domain.finish("item", Some(&owner), scope).get(0).to_value();
        assert_eq!(output[0]["saved"], source["group"]);
        assert_eq!(
            output[1]["saved"],
            json!({"members":[{"n":1,"ok":true},{"n":3}]})
        );
        assert!(output[1].get("group").is_none());
    }
}
