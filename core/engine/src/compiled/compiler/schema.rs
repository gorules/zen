use super::{lane, Arc, Cell, Column, Name, Slot, Slots, Storage, View};
use crate::nodes::input::dates::DeclaredDates;
use crate::nodes::{
    validator_cache::ValidatorCache,
    variable_json::{Guards, VariableJson, VariableNode},
};
use jsonschema::Validator;
use serde_json::Value;
use zen_expression::lane::rows::ByRow;

/// A proof that rows are valid as they are. Rows without one still go through
/// NodeContext::validate, including its null retry.
pub(in crate::compiled) struct Validation {
    root: Property,
    /// Text which an input node turns into dates, and where it puts them.
    pub dates: Vec<(Slot, Slot)>,
}
struct Property {
    key: Name,
    required: bool,
    check: Option<Check>,
}
enum Check {
    Record(Vec<Property>),
    List(usize, Option<Box<Check>>),
    Number,
    Integer,
    Text,
    Bool,
    Valid(Arc<Validator<VariableJson>>),
    /// Dates in places where only the node itself looks for them.
    Dated,
}

impl Validation {
    /// The slots are those of the input and the value of an input node.
    pub(super) fn link(
        schema: &Value,
        whole: Arc<Validator<VariableJson>>,
        slots: &mut Slots,
        place: Option<(Slot, Slot)>,
    ) -> Self {
        let mut dates = vec![];
        let referring = Self::find(schema, &|k, _| k == "$ref");
        let check = (!referring)
            .then(|| Check::link(schema, slots, place, place.is_some(), &mut dates))
            .flatten();
        let check = check.unwrap_or_else(|| match place {
            Some(_) if Self::dated(schema) => Check::Dated,
            _ => Check::Valid(whole),
        });
        let root = Property {
            key: "".into(),
            required: true,
            check: Some(check),
        };
        Self { root, dates }
    }
    fn find(schema: &Value, test: &impl Fn(&str, &Value) -> bool) -> bool {
        match schema {
            Value::Object(o) => o.iter().any(|(k, v)| test(k, v) || Self::find(v, test)),
            Value::Array(a) => a.iter().any(|v| Self::find(v, test)),
            _ => false,
        }
    }
    fn dated(schema: &Value) -> bool {
        Self::find(schema, &|k, v| {
            k == "format" && matches!(v.as_str(), Some("date" | "date-time"))
        })
    }
    pub(in crate::compiled) fn exceptions(
        &self,
        data: &Storage,
        root: Slot,
        rows: &[usize],
    ) -> Vec<usize> {
        let mut passed = vec![true; rows.len()];
        self.root.test(data.view(root), rows, &mut passed);
        let rows = rows.iter().zip(passed);
        rows.filter_map(|(&r, passed)| (!passed).then_some(r))
            .collect()
    }
}

impl Check {
    const NOTES: [&str; 6] = [
        "$schema",
        "title",
        "description",
        "examples",
        "$comment",
        "default",
    ];
    fn link(
        schema: &Value,
        slots: &mut Slots,
        place: Option<(Slot, Slot)>,
        input: bool,
        dates: &mut Vec<(Slot, Slot)>,
    ) -> Option<Self> {
        let only = |keys: &[&str]| {
            let known = |k: &String| Self::NOTES.contains(&&**k) || keys.contains(&&**k);
            schema.as_object().is_some_and(|o| o.keys().all(known))
        };
        Some(match schema.get("type").and_then(Value::as_str) {
            Some("object") if only(&["type", "required", "properties"]) => {
                let mut fields = vec![];
                for (key, schema) in schema["properties"].as_object().into_iter().flatten() {
                    let place = place.map(|(a, b)| (slots.field(a, key), slots.field(b, key)));
                    fields.push(Property {
                        key: key.as_str().into(),
                        required: false,
                        check: Some(Self::link(schema, slots, place, input, dates)?),
                    })
                }
                for key in schema["required"].as_array().into_iter().flatten() {
                    let key = key.as_str()?;
                    match fields.iter_mut().find(|f| *f.key == *key) {
                        Some(field) => field.required = true,
                        None => fields.push(Property {
                            key: key.into(),
                            required: true,
                            check: None,
                        }),
                    }
                }
                Self::Record(fields)
            }
            Some("array")
                if only(&["type", "minItems", "items"]) && !schema["items"].is_array() =>
            {
                let least = schema.get("minItems").map_or(Some(0), Value::as_u64)?;
                let items = schema.get("items");
                let items = items.map(|items| Self::link(items, slots, None, input, dates));
                let items = match items {
                    Some(items) => Some(Box::new(items?)),
                    None => None,
                };
                Self::List(least.try_into().ok()?, items)
            }
            Some("integer") if only(&["type"]) => Self::Integer,
            Some("number") if only(&["type"]) => Self::Number,
            Some("boolean") if only(&["type"]) => Self::Bool,
            Some("string") if only(&["type"]) => Self::Text,
            _ => {
                if input && Validation::dated(schema) {
                    match place.filter(|_| DeclaredDates::declared(schema)) {
                        Some(place) => dates.push(place),
                        None => return Some(Self::Dated),
                    }
                }
                Self::Valid(ValidatorCache::compile(schema).ok()?.into())
            }
        })
    }
    fn accepts(&self, v: &Cell) -> bool {
        match self {
            Self::Record(fields) => {
                v.is_record() && fields.iter().all(|f| f.accepts(&v.field(&f.key)))
            }
            Self::List(least, items) => v.list_len().is_some_and(|len| {
                let items = items.as_ref();
                len >= *least
                    && items.is_none_or(|check| (0..len).all(|i| check.accepts(&v.element(i))))
            }),
            Self::Number => v.number().is_some(),
            Self::Integer => v.number().is_some_and(|n| n.is_integer()),
            Self::Text => v.text().is_some(),
            Self::Bool => matches!(v, Cell::Bool(_)),
            Self::Valid(validator) => {
                validator.is_valid(VariableNode::new(&v.materialize(), &Guards::default()))
            }
            Self::Dated => false,
        }
    }
    /// Whether every value of such a column passes.
    fn covers(&self, column: Column) -> bool {
        matches!(
            (self, column),
            (Self::Number, Column::I64(_) | Column::Decimal(_))
                | (Self::Integer, Column::I64(_))
                | (Self::Bool, Column::Bool(_))
                | (Self::Text, Column::Text(_))
        )
    }
}

impl Property {
    fn accepts(&self, v: &Cell) -> bool {
        match (v, &self.check) {
            (Cell::Missing, _) => !self.required,
            (v, Some(check)) => check.accepts(v),
            _ => true,
        }
    }
    /// Strike out the rows which do not pass. Records in columns are tested a
    /// field at a time, whole ones a row at a time.
    fn test(&self, view: View, rows: &[usize], passed: &mut [bool]) {
        let records = |rows| match view.whole() {
            Some(Column::Computed(data, slot)) => data.reader(slot).records(rows),
            Some(Column::Any(_) | Column::Json(_) | Column::Refs(_)) => false,
            _ => lane::Reader::from(view).records(rows),
        };
        let strike = |passed: &mut [bool], test: &dyn Fn(usize) -> bool| {
            let rows = passed.iter_mut().zip(rows);
            rows.for_each(|(passed, &r)| *passed = *passed && test(r))
        };
        match &self.check {
            Some(check) if check.covers(view.base()) && rows.iter().all(|&r| r < view.len()) => {}
            Some(Check::Record(fields)) if records(rows) => {
                for f in fields {
                    match view.field(&f.key) {
                        Some(field) => f.test(field, rows, passed),
                        None => strike(passed, &|r| f.accepts(&view.at(r).field(&f.key))),
                    }
                }
            }
            _ => strike(passed, &|r| self.accepts(&view.at(r))),
        }
    }
}
