use std::sync::Arc;

use ahash::{HashMap, HashMapExt, HashSet};
use zen_expression::context::Timezone;
use zen_expression::variable::Variable;
use zen_types::view::ValueRef;

use crate::nodes::input::dates::DeclaredDates;
use crate::policy::ir::{DataModelIr, DictionaryIr, Property, PropertyTypeIr};
use crate::policy::refs::{Pools, RefPoolIndex};
use crate::policy::MAX_RECURSION_DEPTH;
use crate::workspace::db::Db;
use crate::workspace::types::InputValidationError;

impl Db {
    pub(crate) fn input_schema(&self, policy_path: &str) -> InputSchema {
        let entities = self.visible_entities(policy_path);
        let globals = self.visible_globals(policy_path);
        let visible_dms = self.visible_data_models(policy_path);
        let (roots, ref_targets) =
            DataModelIr::classify_roots(visible_dms.iter().map(|dm| dm.as_ref()));
        InputSchema {
            entities,
            globals,
            roots,
            ref_targets,
            dictionaries: self.unit(policy_path).dictionaries.clone(),
        }
    }

    fn visible_globals(&self, policy_path: &str) -> HashMap<Arc<str>, Property> {
        let visible = self.visible_policies(policy_path);
        let mut sorted: Vec<Arc<str>> = visible.iter().cloned().collect();
        sorted.sort();
        let mut out: HashMap<Arc<str>, Property> = HashMap::new();
        for pp in &sorted {
            let Some(parsed) = self.parsed(pp) else {
                continue;
            };
            for (_, dm) in parsed.policy.global_data_models() {
                for prop in &dm.properties {
                    out.entry(prop.name.clone()).or_insert_with(|| prop.clone());
                }
            }
        }
        out
    }

    fn visible_data_models(&self, policy_path: &str) -> Vec<Arc<DataModelIr>> {
        let entities = self.visible_entities(policy_path);
        let visible = self.visible_policies(policy_path);
        let mut sorted: Vec<Arc<str>> = visible.iter().cloned().collect();
        sorted.sort();
        let mut out: Vec<Arc<str>> = entities.values().map(|d| d.name.clone()).collect();
        out.sort();
        let mut result: Vec<Arc<DataModelIr>> = out
            .into_iter()
            .filter_map(|name| entities.get(&name).cloned())
            .collect();
        for pp in &sorted {
            let Some(parsed) = self.parsed(pp) else {
                continue;
            };
            for (_, dm) in parsed.policy.global_data_models() {
                result.push(Arc::new(dm.clone()));
            }
        }
        result
    }
}

pub(crate) struct InputSchema {
    entities: Arc<HashMap<Arc<str>, Arc<DataModelIr>>>,
    globals: HashMap<Arc<str>, Property>,
    roots: HashSet<Arc<str>>,
    ref_targets: HashSet<Arc<str>>,
    dictionaries: HashMap<Arc<str>, Arc<DictionaryIr>>,
}

impl InputSchema {
    /// Prove an entire native layout valid when the declared fields are dense
    /// primitives. Irregular cells, dates and relationships use the validator.
    pub(crate) fn accepts_columns(&self, columns: &zen_types::view::Columns<'_>) -> bool {
        use zen_types::view::Column;
        fn valid(
            schema: &InputSchema,
            c: &zen_types::view::Columns<'_>,
            p: &Property,
            depth: usize,
        ) -> bool {
            let Some(field) = c.get(&p.name) else {
                return true;
            };
            if depth >= MAX_RECURSION_DEPTH || field.len() != c.len() {
                return false;
            }
            let field = match (p.array, field) {
                (true, Column::List(o, items))
                    if o.first() == Some(&0)
                        && o.last() == Some(&items.len())
                        && o.windows(2).all(|w| w[0] <= w[1]) =>
                {
                    *items
                }
                (true, _) => return false,
                (false, c) => c,
            };
            match (&p.kind, field) {
                (PropertyTypeIr::Boolean, Column::Bool(_))
                | (PropertyTypeIr::Number, Column::I64(_) | Column::Decimal(_))
                | (PropertyTypeIr::String, Column::Text(_)) => true,
                (PropertyTypeIr::Relationship { target }, Column::Struct(child)) => {
                    schema.entities.get(target).is_some_and(|m| {
                        m.properties
                            .iter()
                            .all(|p| valid(schema, child, p, depth + 1))
                    })
                }
                _ => false,
            }
        }
        self.ref_targets.is_empty()
            && self.globals.values().all(|p| valid(self, columns, p, 0))
            && self.roots.iter().all(|name| match columns.get(name) {
                None => true,
                Some(Column::Struct(c)) if c.len() == columns.len() => self
                    .entities
                    .get(name)
                    .is_some_and(|m| m.properties.iter().all(|p| valid(self, c, p, 1))),
                _ => false,
            })
    }
    pub(crate) fn accepts(&self, input: &ValueRef<'_>, pools: &Pools) -> bool {
        input.is_null()
            || input.is_record()
                && self.ref_targets.iter().all(|name| {
                    Self::accepts_items(&input.field(name), |item| {
                        self.accepts_entity(item, name, 0, pools)
                    })
                })
                && self.roots.iter().all(|name| {
                    let value = input.field(name);
                    value.is_null() || self.accepts_entity(&value, name, 0, pools)
                })
                && self
                    .globals
                    .values()
                    .all(|p| self.accepts_property(&input.field(&p.name), p, 0, pools))
    }

    fn accepts_items(list: &ValueRef<'_>, accepts: impl Fn(&ValueRef<'_>) -> bool) -> bool {
        list.is_null()
            || list.list_len().is_some_and(|len| {
                (0..len).all(|i| {
                    let item = list.element(i);
                    item.is_null() || accepts(&item)
                })
            })
    }

    fn accepts_entity(
        &self,
        value: &ValueRef<'_>,
        name: &str,
        depth: usize,
        pools: &Pools,
    ) -> bool {
        depth < MAX_RECURSION_DEPTH
            && value.is_record()
            && self.entities.get(name).is_none_or(|model| {
                let mut properties = model.properties.iter();
                properties
                    .all(|p| self.accepts_property(&value.field(&p.name), p, depth + 1, pools))
            })
    }

    fn accepts_property(
        &self,
        value: &ValueRef<'_>,
        property: &Property,
        depth: usize,
        pools: &Pools,
    ) -> bool {
        let accepts = |v: &ValueRef<'_>| match &property.kind {
            PropertyTypeIr::String => v.text().is_some(),
            PropertyTypeIr::Number => v.number().is_some(),
            PropertyTypeIr::Boolean => matches!(v, ValueRef::Bool(_)),
            PropertyTypeIr::Date => {
                matches!(v, ValueRef::Owned(v) if zen_expression::DateValue::is(v))
            }
            PropertyTypeIr::Enum(values) => {
                (v.text()).is_some_and(|text| values.iter().any(|v| **v == *text))
            }
            PropertyTypeIr::Reference { target } => {
                v.text().is_some_and(|id| pools.find(target, id).is_some())
            }
            PropertyTypeIr::Relationship { target } => match self.dictionaries.get(target) {
                Some(dict) if !self.entities.contains_key(target) => {
                    (v.text()).is_some_and(|text| dict.values().any(|v| **v == *text))
                }
                _ => self.accepts_entity(v, target, depth, pools),
            },
        };
        match property.array {
            true => Self::accepts_items(value, accepts),
            false => value.is_null() || accepts(value),
        }
    }

    pub(crate) fn validate(&self, input: &Variable) -> Vec<InputValidationError> {
        let ref_pools = RefPoolIndex::from_input(input, self.ref_targets.iter().cloned());
        let mut validator = InputValidator {
            entities: &self.entities,
            dictionaries: &self.dictionaries,
            ref_pools: &ref_pools,
            errors: Vec::new(),
            depth: 0,
        };

        let Some(input_obj) = input.as_object() else {
            if !matches!(input, Variable::Null) {
                validator.errors.push(InputValidationError {
                    path: String::new(),
                    expected: "object".into(),
                    got: input.type_name().into(),
                });
            }
            return validator.errors;
        };

        for (key, val) in input_obj.borrow().iter() {
            if matches!(val, Variable::Null) {
                continue;
            }
            let key_str: &str = key.as_ref();
            if self.ref_targets.contains(key_str) {
                validator.validate_array_of_entity(val, key_str, key_str.to_string());
            } else if self.roots.contains(key_str) {
                validator.validate_entity(val, key_str, key_str.to_string());
            } else if let Some(prop) = self.globals.get(key_str) {
                validator.validate_global(val, prop, key_str.to_string());
            }
        }

        validator.errors
    }
}

impl InputSchema {
    pub(crate) fn convert_dates(&self, input: &Variable, zone: Timezone) -> Option<Variable> {
        DeclaredDates::rewrite_fields(input, |key, value| {
            if self.ref_targets.contains(key) {
                DeclaredDates::rewrite_items(value, |item| self.convert_entity(item, key, 0, zone))
            } else if self.roots.contains(key) {
                self.convert_entity(value, key, 0, zone)
            } else {
                self.convert_property(value, self.globals.get(key)?, 0, zone)
            }
        })
    }

    fn convert_entity(
        &self,
        value: &Variable,
        entity: &str,
        depth: usize,
        zone: Timezone,
    ) -> Option<Variable> {
        if depth >= MAX_RECURSION_DEPTH {
            return None;
        }
        let model = self.entities.get(entity)?;
        DeclaredDates::rewrite_fields(value, |key, child| {
            let property = model.properties.iter().find(|p| *p.name == *key)?;
            self.convert_property(child, property, depth + 1, zone)
        })
    }

    fn convert_property(
        &self,
        value: &Variable,
        property: &Property,
        depth: usize,
        zone: Timezone,
    ) -> Option<Variable> {
        let convert_one = |item: &Variable| match &property.kind {
            PropertyTypeIr::Date => match item {
                Variable::String(text) => zen_expression::DateValue::from_text(text, zone),
                _ => None,
            },
            PropertyTypeIr::Relationship { target } if self.entities.contains_key(target) => {
                self.convert_entity(item, target, depth, zone)
            }
            _ => None,
        };
        match property.array {
            true => DeclaredDates::rewrite_items(value, convert_one),
            false => convert_one(value),
        }
    }
}

struct InputValidator<'a> {
    entities: &'a HashMap<Arc<str>, Arc<DataModelIr>>,
    dictionaries: &'a HashMap<Arc<str>, Arc<DictionaryIr>>,
    ref_pools: &'a RefPoolIndex,
    errors: Vec<InputValidationError>,
    depth: usize,
}

impl InputValidator<'_> {
    fn validate_entity(&mut self, value: &Variable, entity_name: &str, path: String) {
        if self.depth >= MAX_RECURSION_DEPTH {
            self.errors.push(InputValidationError {
                path,
                expected: format!("entity nesting within {MAX_RECURSION_DEPTH} levels"),
                got: "deeper".into(),
            });
            return;
        }
        let Some(obj) = value.as_object() else {
            self.errors.push(InputValidationError {
                path,
                expected: format!("object ({entity_name})"),
                got: value.type_name().into(),
            });
            return;
        };
        let Some(dm) = self.entities.get(entity_name) else {
            return;
        };

        self.depth += 1;
        let dm_props = dm.clone();
        for (key, val) in obj.borrow().iter() {
            if matches!(val, Variable::Null) {
                continue;
            }
            let Some(prop) = dm_props
                .properties
                .iter()
                .find(|p| *p.name == *key.as_str())
            else {
                continue;
            };
            let child_path = format!("{path}.{}", prop.name);
            if prop.array {
                self.validate_array_of_property(val, prop, child_path);
            } else {
                self.validate_kind(val, &prop.kind, child_path);
            }
        }
        self.depth -= 1;
    }

    fn validate_global(&mut self, value: &Variable, prop: &Property, path: String) {
        if prop.array {
            self.validate_array_of_property(value, prop, path);
        } else {
            self.validate_kind(value, &prop.kind, path);
        }
    }

    fn validate_array_of_property(&mut self, value: &Variable, prop: &Property, path: String) {
        let Some(arr) = value.as_array() else {
            self.errors.push(InputValidationError {
                path,
                expected: format!("array of {}", prop.kind),
                got: value.type_name().into(),
            });
            return;
        };
        for (i, item) in arr.borrow().iter().enumerate() {
            if matches!(item, Variable::Null) {
                continue;
            }
            self.validate_kind(item, &prop.kind, format!("{path}[{i}]"));
        }
    }

    fn validate_array_of_entity(&mut self, value: &Variable, entity_name: &str, path: String) {
        let Some(arr) = value.as_array() else {
            self.errors.push(InputValidationError {
                path,
                expected: format!("array of {entity_name}"),
                got: value.type_name().into(),
            });
            return;
        };
        for (i, item) in arr.borrow().iter().enumerate() {
            if matches!(item, Variable::Null) {
                continue;
            }
            self.validate_entity(item, entity_name, format!("{path}[{i}]"));
        }
    }

    fn validate_kind(&mut self, value: &Variable, kind: &PropertyTypeIr, path: String) {
        let ok = match kind {
            PropertyTypeIr::String => matches!(value, Variable::String(_)),
            PropertyTypeIr::Enum(values) => {
                self.validate_enum(value, values, path);
                return;
            }
            PropertyTypeIr::Number => matches!(value, Variable::Number(_)),
            PropertyTypeIr::Boolean => matches!(value, Variable::Bool(_)),
            PropertyTypeIr::Date => match value {
                Variable::String(text) => {
                    text.is_empty() || zen_expression::DateValue::is_text(text)
                }
                other => zen_expression::DateValue::is(other),
            },
            PropertyTypeIr::Reference { target } => {
                self.validate_reference(value, target, path);
                return;
            }
            PropertyTypeIr::Relationship { target } => {
                if !self.entities.contains_key(target) {
                    if let Some(dict) = self.dictionaries.get(target) {
                        let values: Vec<Arc<str>> = dict.values().cloned().collect();
                        self.validate_enum(value, &values, path);
                        return;
                    }
                }
                self.validate_entity(value, target, path);
                return;
            }
        };
        if !ok {
            self.errors.push(InputValidationError {
                path,
                expected: kind.to_string(),
                got: value.type_name().into(),
            });
        }
    }

    fn validate_enum(&mut self, value: &Variable, values: &[Arc<str>], path: String) {
        let Some(s) = value.as_rc_str() else {
            self.errors.push(InputValidationError {
                path,
                expected: format!(
                    "one of {}",
                    values
                        .iter()
                        .map(|v| format!("'{v}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                got: value.type_name().into(),
            });
            return;
        };
        if !values.iter().any(|v| v.as_ref() == s.as_ref()) {
            self.errors.push(InputValidationError {
                path,
                expected: format!(
                    "one of {}",
                    values
                        .iter()
                        .map(|v| format!("'{v}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                got: format!("'{s}'"),
            });
        }
    }

    fn validate_reference(&mut self, value: &Variable, target: &Arc<str>, path: String) {
        let Some(id) = value.as_rc_str() else {
            self.errors.push(InputValidationError {
                path,
                expected: format!("reference id (string → {target})"),
                got: value.type_name().into(),
            });
            return;
        };
        if !self.ref_pools.contains(target, &id) {
            self.errors.push(InputValidationError {
                path,
                expected: format!("reference id present in '{target}' pool"),
                got: format!("'{id}' (not found)"),
            });
        }
    }
}
