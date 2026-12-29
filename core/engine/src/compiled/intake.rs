//! Checks the input of a policy by its columns. Single values are only read
//! where the type of a column does not settle them.
use super::{Cell, Column, Columns, EntityList, Slot, Slots, Step};
use crate::policy::ir::{Property, PropertyTypeIr};
use crate::policy::refs::Pools;
use crate::policy::validator::InputSchema;
use crate::policy::MAX_RECURSION_DEPTH;
use zen_expression::context::Timezone;
use zen_expression::lane::rows::ByRow;

pub(super) struct Intake<'c, 'a> {
    pub schema: &'c InputSchema,
    pub layout: &'a Slots,
    pub lists: &'c [EntityList],
    pub pools: &'c [Pools],
    pub zone: Timezone,
    /// Rows whose values are all valid, once these dates are in place.
    pub passed: Vec<bool>,
    pub dates: Vec<Dates<'a>>,
}
/// A column with text turned into dates.
pub(super) struct Dates<'a> {
    pub list: Option<usize>,
    pub slot: Slot,
    pub values: Vec<Cell<'a>>,
}
#[derive(Clone, Copy)]
struct Place<'p> {
    slot: Option<Slot>,
    list: Option<usize>,
    /// The row each value belongs to.
    parents: Option<&'p [usize]>,
    depth: usize,
}

impl<'a> Intake<'_, 'a> {
    pub fn check(&mut self, input: &Columns<'a>) {
        let schema = self.schema;
        let root = Place {
            slot: Some(Slot::ROOT),
            list: None,
            parents: None,
            depth: 0,
        };
        if !self.record(input, &schema.inputs, root) {
            self.passed.fill(false)
        }
    }
    /// These are false if a date has no slot to be put in.
    fn record(&mut self, values: &Columns<'a>, properties: &[Property], at: Place) -> bool {
        properties.iter().all(|p| {
            let Some(column) = values.get(&p.name) else {
                return true;
            };
            let slot = at.slot;
            let slot = slot.and_then(|s| self.layout.get(s, Step::Field(p.name.as_ref().into())));
            let at = Place { slot, ..at };
            self.property(column, values.len(), p, at) || self.cells(column, values.len(), p, at)
        })
    }
    fn property(&mut self, column: Column<'a>, len: usize, p: &Property, at: Place) -> bool {
        let schema = self.schema;
        if column.len() != len {
            return false;
        }
        match (column, p.array, &p.kind) {
            (Column::List(offsets, items), true, _) if Column::contiguous(offsets, items.len()) => {
                let parents = Column::parents(offsets, 0..len);
                let list = self.lists.iter().position(|l| Some(l.source) == at.slot);
                let list = list.filter(|_| at.list.is_none());
                let owners = at.parents;
                let parents: Vec<_> = match owners {
                    Some(owners) => parents.into_iter().map(|i| owners[i]).collect(),
                    None => parents,
                };
                let at = Place {
                    slot: list.map(|i| self.lists[i].item),
                    list,
                    parents: Some(&parents),
                    depth: at.depth,
                };
                let item = Property {
                    array: false,
                    ..p.clone()
                };
                self.property(*items, items.len(), &item, at)
                    || self.cells(*items, items.len(), &item, at)
            }
            (Column::Struct(values), false, PropertyTypeIr::Relationship { target }) => {
                let model = schema.entities.get(target);
                model.is_some_and(|model| {
                    let depth = at.depth + 1;
                    at.depth < MAX_RECURSION_DEPTH
                        && self.record(values, &model.properties, Place { depth, ..at })
                })
            }
            (column, false, kind) => {
                let mut values = column;
                while let Column::Nullable(v, _) | Column::Present(v, _) = values {
                    values = *v
                }
                matches!(
                    (kind, values),
                    (PropertyTypeIr::String, Column::Text(_) | Column::Utf8(..))
                        | (PropertyTypeIr::Number, Column::I64(_) | Column::Decimal(_))
                        | (PropertyTypeIr::Boolean, Column::Bool(_))
                )
            }
            _ => false,
        }
    }
    fn cells(&mut self, column: Column<'a>, len: usize, p: &Property, at: Place) -> bool {
        let schema = self.schema;
        let mut dates: Option<Vec<Cell>> = None;
        for i in 0..len {
            let row = at.parents.map_or(i, |rows| rows[i]);
            let accepts = |v: &Cell| schema.fits(v, p, at.depth, self.pools.get(row));
            let mut v = column.at(i);
            if !accepts(&v) {
                let date = schema.convert_property(&v.materialize(), p, at.depth, self.zone);
                match date.map(Cell::from).filter(accepts) {
                    Some(_) if at.slot.is_none() => return false,
                    Some(date) => {
                        dates.get_or_insert_with(|| (0..i).map(|i| column.at(i)).collect());
                        v = date
                    }
                    None => self.passed[row] = false,
                }
            }
            if let Some(dates) = &mut dates {
                dates.push(v)
            }
        }
        if let (Some(values), Some(slot)) = (dates, at.slot) {
            let list = at.list;
            self.dates.push(Dates { list, slot, values })
        }
        true
    }
}

impl InputSchema {
    /// Is this input valid as it is, without a date to convert?
    pub(super) fn accepts(&self, input: &Cell, pools: Option<&Pools>) -> bool {
        let fits = |p: &Property| self.fits(&input.field(&p.name), p, 0, pools);
        input.is_null() || input.is_record() && self.inputs.iter().all(fits)
    }
    fn fits(&self, value: &Cell, p: &Property, depth: usize, pools: Option<&Pools>) -> bool {
        let one = |v: &Cell| match &p.kind {
            _ if v.is_null() => true,
            PropertyTypeIr::String => v.text().is_some(),
            PropertyTypeIr::Number => v.number().is_some(),
            PropertyTypeIr::Boolean => matches!(v, Cell::Bool(_)),
            PropertyTypeIr::Date => match v {
                Cell::Dynamic(d) => d.type_name() == "date",
                v => v.text().is_some_and(str::is_empty),
            },
            PropertyTypeIr::Enum(values) => {
                (v.text()).is_some_and(|text| values.iter().any(|v| **v == *text))
            }
            PropertyTypeIr::Reference { target } => {
                let found = |id| pools.and_then(|pools| pools.find(target, id)).is_some();
                v.text().is_some_and(found)
            }
            PropertyTypeIr::Relationship { target } => {
                match (self.entities.get(target), self.dictionaries.get(target)) {
                    (None, Some(names)) => {
                        (v.text()).is_some_and(|text| names.values().any(|v| **v == *text))
                    }
                    (model, _) => {
                        let fits = |p: &Property| self.fits(&v.field(&p.name), p, depth + 1, pools);
                        depth < MAX_RECURSION_DEPTH
                            && v.is_record()
                            && model.is_none_or(|m| m.properties.iter().all(fits))
                    }
                }
            }
        };
        if !p.array || value.is_null() {
            return one(value);
        }
        let items = |len| (0..len).all(|i| one(&value.element(i)));
        value.list_len().is_some_and(items)
    }
    /// Give each date a slot, in the input or in the items of a list.
    pub(super) fn place(&self, slots: &mut Slots, lists: &[EntityList]) {
        for p in &self.inputs {
            self.place_property(p, Slot::ROOT, slots, lists, &mut vec![])
        }
    }
    fn place_property<'s>(
        &'s self,
        p: &'s Property,
        parent: Slot,
        slots: &mut Slots,
        lists: &[EntityList],
        within: &mut Vec<&'s str>,
    ) {
        if !self.dated(p, &mut vec![]) {
            return;
        }
        let mut slot = slots.field(parent, &p.name);
        let PropertyTypeIr::Relationship { target } = &p.kind else {
            return;
        };
        if p.array {
            match lists.iter().find(|l| l.source == slot) {
                Some(list) => slot = list.item,
                None => return,
            }
        }
        if !within.contains(&&**target) {
            within.push(target);
            for p in self.entities.get(target).iter().flat_map(|m| &m.properties) {
                self.place_property(p, slot, slots, lists, within)
            }
            within.pop();
        }
    }
    fn dated<'s>(&'s self, p: &'s Property, seen: &mut Vec<&'s str>) -> bool {
        match &p.kind {
            PropertyTypeIr::Date => true,
            PropertyTypeIr::Relationship { target } if !seen.contains(&&**target) => {
                seen.push(target);
                let mut models = self.entities.get(target).into_iter();
                models.any(|m| m.properties.iter().any(|p| self.dated(p, seen)))
            }
            _ => false,
        }
    }
}
