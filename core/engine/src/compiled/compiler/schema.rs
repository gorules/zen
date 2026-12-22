use super::*;
use crate::nodes::{
    validator_cache::ValidatorCache,
    variable_json::{Guards, VariableJson, VariableNode},
};
use jsonschema::Validator;
use serde_json::Value;

/// A proof of success for independent properties. Anything inconclusive
/// still goes through NodeContext::validate, including its null retry.
pub(in crate::compiled) struct Validation(Vec<Property>);
struct Property {
    field: Slot,
    required: bool,
    check: Check,
}
enum Check {
    Present,
    Number,
    Integer,
    Text,
    Bool,
    Scalar(Validator<VariableJson>),
}
impl Validation {
    pub(super) fn link(schema: &Value, slots: &mut Slots, root: Slot) -> Option<Self> {
        let obj = schema.as_object()?;
        if obj.get("type")?.as_str()? != "object"
            || obj.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "type"
                        | "required"
                        | "properties"
                        | "$schema"
                        | "title"
                        | "description"
                        | "examples"
                        | "$comment"
                )
            })
        {
            return None;
        }
        let mut fields = Vec::new();
        if let Some(props) = obj.get("properties") {
            for (k, spec) in props.as_object()? {
                let map = spec.as_object()?;
                if map.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "type"
                            | "minimum"
                            | "maximum"
                            | "exclusiveMinimum"
                            | "exclusiveMaximum"
                            | "multipleOf"
                            | "minLength"
                            | "maxLength"
                            | "pattern"
                            | "enum"
                            | "const"
                            | "description"
                            | "title"
                            | "default"
                    )
                }) {
                    return None;
                }
                let check = match (map.len(), spec.get("type").and_then(Value::as_str)) {
                    (1, Some("integer")) => Check::Integer,
                    (1, Some("number")) => Check::Number,
                    (1, Some("boolean")) => Check::Bool,
                    (1, Some("string")) => Check::Text,
                    _ => Check::Scalar(ValidatorCache::compile(spec).ok()?),
                };
                fields.push(Property {
                    field: slots.field(root, k),
                    required: false,
                    check,
                });
            }
        }
        if let Some(required) = obj.get("required") {
            for k in required.as_array()? {
                let field = slots.field(root, k.as_str()?);
                if let Some(p) = fields.iter_mut().find(|p| p.field == field) {
                    p.required = true
                } else {
                    fields.push(Property {
                        field,
                        required: true,
                        check: Check::Present,
                    })
                }
            }
        }
        Some(Self(fields))
    }

    pub(in crate::compiled) fn exceptions(
        &self,
        data: &Storage,
        root: Slot,
        input: bool,
        rows: &[usize],
    ) -> Vec<usize> {
        let native = data.input(root);
        let dense = native.is_some_and(Column::flat_record);
        let mut rejected = Vec::new();
        // A successful input must also require no conversion of dynamic dates.
        if !dense && (input || !data.record_scope(root)) {
            for (i, &r) in rows.iter().enumerate() {
                let v = data.at(root, r);
                if !v.is_record() || input && !matches!(v, Cell::Json(_)) {
                    rejected.resize(rows.len(), false);
                    rejected[i] = true;
                }
            }
        }
        let guards = Guards::default();
        for p in &self.0 {
            if let Some(col) = data.column(p.field) {
                if col.len() >= data.len()
                    && matches!(
                        (&p.check, col),
                        (Check::Number, Column::I64(_) | Column::Decimal(_))
                            | (Check::Integer, Column::I64(_))
                            | (Check::Bool, Column::Bool(_))
                            | (Check::Text, Column::Text(_))
                    )
                {
                    continue;
                }
            }
            for (i, &r) in rows.iter().enumerate() {
                if rejected.get(i) == Some(&true) {
                    continue;
                }
                let v = data.at(p.field, r);
                let valid = if matches!(v, Cell::Missing) {
                    !p.required
                } else {
                    match &p.check {
                        Check::Present => true,
                        Check::Number => v.number().is_some(),
                        Check::Integer => v.number().is_some_and(|x| x.is_integer()),
                        Check::Bool => matches!(v, Cell::Bool(_)),
                        Check::Text => v.text().is_some(),
                        Check::Scalar(validator) => {
                            validator.is_valid(VariableNode::new(&v.materialize(), &guards))
                        }
                    }
                };
                if !valid {
                    rejected.resize(rows.len(), false);
                    rejected[i] = true;
                }
            }
        }
        rejected
            .into_iter()
            .zip(rows)
            .filter_map(|(bad, &r)| bad.then_some(r))
            .collect()
    }
}
