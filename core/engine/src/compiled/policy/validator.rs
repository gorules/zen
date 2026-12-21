use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use ahash::{HashMap, HashMapExt, HashSet};
use zen_expression::variable::Variable;

use crate::compiled::census::Census;
use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::leaf::Dating;
use crate::compiled::runtime::{ColumnSlot, Key, RawLayout};
use crate::policy::ir::{DataModelIr, DictionaryIr, Property, PropertyTypeIr};
use crate::policy::refs::RefPoolIndex;
use crate::policy::MAX_RECURSION_DEPTH;
use crate::workspace::db::Db;
use crate::workspace::types::InputValidationError;
use zen_expression::lane::{Bits, Column, Columns, Values};
use zen_types::symbol::Symbol;

type Properties = HashMap<Key, Arc<Property>>;
type Entities = HashMap<Key, Properties>;

impl InputSchema {
    pub(crate) fn of(db: &Db, policy_path: &str) -> InputSchema {
        let entities = db.visible_entities(policy_path);
        let globals = Self::visible_globals(db, policy_path);
        let visible_dms = Self::visible_data_models(db, policy_path);
        let (roots, ref_targets) =
            DataModelIr::classify_roots(visible_dms.iter().map(|dm| dm.as_ref()));
        let dated = InputSchema::dated(&entities);
        // Preserve the first declaration, including duplicate properties.
        // Native binding and irregular row validation use the same index.
        let entities = Arc::new(
            entities
                .iter()
                .map(|(name, model)| {
                    let mut by_name = Properties::default();
                    for prop in &model.properties {
                        by_name
                            .entry(prop.name.clone())
                            .or_insert_with(|| Arc::new(prop.clone()));
                    }
                    (name.clone(), by_name)
                })
                .collect(),
        );
        InputSchema {
            has_dates: !dated.is_empty()
                || globals
                    .values()
                    .any(|p| matches!(p.kind, PropertyTypeIr::Date)),
            entities,
            globals,
            roots,
            ref_targets,
            dated: Arc::new(dated),
            dictionaries: db.unit(policy_path).dictionaries.clone(),
        }
    }

    fn visible_globals(db: &Db, policy_path: &str) -> Properties {
        let visible = db.visible_policies(policy_path);
        let mut sorted: Vec<Arc<str>> = visible.iter().cloned().collect();
        sorted.sort();
        let mut out: Properties = HashMap::new();
        for pp in &sorted {
            let Some(parsed) = db.parsed(pp) else {
                continue;
            };
            for (_, dm) in parsed.policy.global_data_models() {
                for prop in &dm.properties {
                    out.entry(prop.name.clone())
                        .or_insert_with(|| Arc::new(prop.clone()));
                }
            }
        }
        out
    }

    fn visible_data_models(db: &Db, policy_path: &str) -> Vec<Arc<DataModelIr>> {
        let entities = db.visible_entities(policy_path);
        let visible = db.visible_policies(policy_path);
        let mut sorted: Vec<Arc<str>> = visible.iter().cloned().collect();
        sorted.sort();
        let mut out: Vec<Arc<str>> = entities.values().map(|d| d.name.clone()).collect();
        out.sort();
        let mut result: Vec<Arc<DataModelIr>> = out
            .into_iter()
            .filter_map(|name| entities.get(&name).cloned())
            .collect();
        for pp in &sorted {
            let Some(parsed) = db.parsed(pp) else {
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
    has_dates: bool,
    entities: Arc<Entities>,
    globals: Properties,
    roots: HashSet<Arc<str>>,
    ref_targets: HashSet<Arc<str>>,
    dated: Arc<HashSet<Arc<str>>>,
    dictionaries: HashMap<Arc<str>, Arc<DictionaryIr>>,
}

impl InputSchema {
    pub(super) fn targets(&self) -> &HashSet<Key> {
        &self.ref_targets
    }

    pub(super) fn has_paths(&self) -> bool {
        !self.roots.is_empty() || !self.globals.is_empty()
    }

    pub(super) fn validate(
        &self,
        input: &Variable,
        ref_pools: Option<&RefPoolIndex>,
    ) -> Vec<InputValidationError> {
        let mut validator = InputValidator {
            entities: &self.entities,
            dictionaries: &self.dictionaries,
            ref_pools,
            errors: Vec::new(),
            places: smallvec::SmallVec::new(),
            depth: 0,
            path: smallvec::SmallVec::new(),
        };

        let Some(input_obj) = input.as_object() else {
            if !matches!(input, Variable::Null) {
                validator.fail("object".into(), input.type_name().into());
            }
            return validator.sorted();
        };

        for (key, val) in input_obj.borrow().iter() {
            if matches!(val, Variable::Null) {
                continue;
            }
            let key_str: &str = key.as_ref();
            validator.path.push(Segment::Key(key.clone()));
            if self.ref_targets.contains(key_str) {
                validator.validate_array_of_entity(val, key_str);
            } else if self.roots.contains(key_str) {
                validator.validate_entity(val, key_str);
            } else if let Some(prop) = self.globals.get(key_str) {
                validator.validate_global(val, prop);
            }
            validator.path.pop();
        }

        validator.sorted()
    }
}

impl InputSchema {
    fn dated(entities: &HashMap<Arc<str>, Arc<DataModelIr>>) -> HashSet<Arc<str>> {
        let mut dated: HashSet<Arc<str>> = HashSet::default();
        loop {
            let before = dated.len();
            for (name, model) in entities.iter() {
                if dated.contains(name) {
                    continue;
                }
                let any = model.properties.iter().any(|p| match &p.kind {
                    PropertyTypeIr::Date => true,
                    PropertyTypeIr::Relationship { target } => dated.contains(target),
                    _ => false,
                });
                if any {
                    dated.insert(name.clone());
                }
            }
            if dated.len() == before {
                return dated;
            }
        }
    }

    fn dates(&self) -> Dates<'_> {
        Dates {
            entities: &self.entities,
            dated: &self.dated,
        }
    }

    pub(crate) fn convert_input(&self, input: &Variable, texts: &DateTexts) -> Option<Variable> {
        if !self.has_dates {
            return None;
        }
        let dates = self.dates();
        DeclaredDates::rewrite_fields(input, |key, value| {
            if self.ref_targets.contains(key) {
                DeclaredDates::rewrite_items(value, |item| {
                    dates.convert_entity(item, key, 0, texts)
                })
            } else if self.roots.contains(key) {
                dates.convert_entity(value, key, 0, texts)
            } else {
                dates.convert_property(value, self.globals.get(key)?, 0, texts)
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn rootless(&self) -> bool {
        self.roots.is_empty()
            && self.globals.is_empty()
            && self.ref_targets.is_empty()
            && !self.entities.is_empty()
    }

    pub(crate) fn root(&self, name: &str) -> bool {
        self.roots.contains(name)
    }

    pub(crate) fn has_dates(&self) -> bool {
        self.has_dates
    }

    pub(crate) fn date_property(&self, path: &str) -> bool {
        self.has_dates()
            && matches!(
                self.dates_at(path),
                Some(DatesAt::Property(property, _)) if matches!(property.kind, PropertyTypeIr::Date)
            )
    }

    pub(crate) fn dates_at(&self, path: &str) -> Option<DatesAt> {
        self.dates_along(path.split('.'))
    }

    fn dates_along<'p>(&self, mut segments: impl Iterator<Item = &'p str>) -> Option<DatesAt> {
        let first = segments.next()?;
        let mut at = if let Some(target) = self.ref_targets.get(first) {
            DatesAt::Items(target.clone(), 0)
        } else if let Some(root) = self.roots.get(first) {
            DatesAt::Entity(root.clone(), 0)
        } else {
            DatesAt::Property(self.globals.get(first)?.clone(), 0)
        };
        let dates = self.dates();
        for segment in segments {
            at = dates.step(&at, segment)?;
        }
        dates.holds(&at).then_some(at)
    }

    pub(crate) fn dating(&self, at: DatesAt, texts: &Rc<DateTexts>) -> Rc<dyn Dating> {
        Rc::new(DatingAt {
            entities: self.entities.clone(),
            dated: self.dated.clone(),
            at,
            texts: texts.clone(),
        })
    }
}

struct Dates<'s> {
    entities: &'s Entities,
    dated: &'s HashSet<Arc<str>>,
}

impl Dates<'_> {
    fn convert_entity(
        &self,
        value: &Variable,
        entity: &str,
        depth: usize,
        texts: &DateTexts,
    ) -> Option<Variable> {
        if depth >= MAX_RECURSION_DEPTH || !self.dated.contains(entity) {
            return None;
        }
        let model = self.entities.get(entity)?;
        DeclaredDates::rewrite_fields(value, |key, child| {
            let property = model.get(key)?;
            self.convert_property(child, property, depth + 1, texts)
        })
    }

    fn convert_property(
        &self,
        value: &Variable,
        property: &Property,
        depth: usize,
        texts: &DateTexts,
    ) -> Option<Variable> {
        let convert_one = |item: &Variable| match &property.kind {
            PropertyTypeIr::Date => match item {
                Variable::String(text) => texts.read(text),
                _ => None,
            },
            PropertyTypeIr::Relationship { target } if self.entities.contains_key(target) => {
                self.convert_entity(item, target, depth, texts)
            }
            _ => None,
        };
        match property.array {
            true => DeclaredDates::rewrite_items(value, convert_one),
            false => convert_one(value),
        }
    }

    fn convert_at(&self, at: &DatesAt, value: &Variable, texts: &DateTexts) -> Option<Variable> {
        match at {
            DatesAt::Entity(name, depth) => self.convert_entity(value, name, *depth, texts),
            DatesAt::Items(name, depth) => DeclaredDates::rewrite_items(value, |item| {
                self.convert_entity(item, name, *depth, texts)
            }),
            DatesAt::Property(property, depth) => {
                self.convert_property(value, property, *depth, texts)
            }
        }
    }

    fn step(&self, at: &DatesAt, segment: &str) -> Option<DatesAt> {
        let (entity, depth) = match at {
            DatesAt::Entity(name, depth) | DatesAt::Items(name, depth) => (name.clone(), *depth),
            DatesAt::Property(property, depth) => match &property.kind {
                PropertyTypeIr::Relationship { target } => (target.clone(), *depth),
                _ => return None,
            },
        };
        if depth >= MAX_RECURSION_DEPTH || !self.dated.contains(&entity) {
            return None;
        }
        let model = self.entities.get(&entity)?;
        let property = model.get(segment)?;
        Some(DatesAt::Property(property.clone(), depth + 1))
    }

    fn holds(&self, at: &DatesAt) -> bool {
        match at {
            DatesAt::Entity(name, depth) | DatesAt::Items(name, depth) => {
                *depth < MAX_RECURSION_DEPTH && self.dated.contains(name)
            }
            DatesAt::Property(property, _) => match &property.kind {
                PropertyTypeIr::Date => true,
                PropertyTypeIr::Relationship { target } => {
                    self.entities.contains_key(target) && self.dated.contains(target)
                }
                _ => false,
            },
        }
    }
}

struct DatingAt {
    entities: Arc<Entities>,
    dated: Arc<HashSet<Arc<str>>>,
    at: DatesAt,
    texts: Rc<DateTexts>,
}

impl DatingAt {
    fn dates(&self) -> Dates<'_> {
        Dates {
            entities: &self.entities,
            dated: &self.dated,
        }
    }

    fn subrule(&self, at: DatesAt) -> Option<Rc<dyn Dating>> {
        self.dates().holds(&at).then(|| {
            Rc::new(DatingAt {
                entities: self.entities.clone(),
                dated: self.dated.clone(),
                at,
                texts: self.texts.clone(),
            }) as Rc<dyn Dating>
        })
    }
}

impl Dating for DatingAt {
    fn convert(&self, value: &Variable) -> Option<Variable> {
        self.dates().convert_at(&self.at, value, &self.texts)
    }

    fn within(&self, field: &str) -> Option<Rc<dyn Dating>> {
        let listed = match &self.at {
            DatesAt::Items(..) => true,
            DatesAt::Property(property, _) => property.array,
            DatesAt::Entity(..) => false,
        };
        if !listed {
            return None;
        }
        self.subrule(self.dates().step(&self.at, field)?)
    }

    fn record(&self) -> bool {
        match &self.at {
            DatesAt::Entity(..) => true,
            DatesAt::Property(property, _) => {
                !property.array && matches!(property.kind, PropertyTypeIr::Relationship { .. })
            }
            DatesAt::Items(..) => false,
        }
    }

    fn member(&self, path: &str) -> Option<Rc<dyn Dating>> {
        let dates = self.dates();
        let mut at = self.at.clone();
        for segment in path.split('.') {
            if matches!(&at, DatesAt::Property(property, _) if property.array) {
                return None;
            }
            at = dates.step(&at, &zen_types::path::DotPath::unescape(segment))?;
        }
        self.subrule(at)
    }
}

pub(crate) struct DateTexts {
    tz: zen_expression::context::Timezone,
    seen: RefCell<HashMap<Box<str>, Option<Variable>>>,
}

impl DateTexts {
    const LIMIT: usize = 8192;

    pub(crate) fn remembered(tz: zen_expression::context::Timezone) -> Self {
        Self {
            tz,
            seen: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) fn read(&self, text: &str) -> Option<Variable> {
        let mut seen = self.seen.borrow_mut();
        if let Some(known) = seen.get(text) {
            return known.clone();
        }
        let value = zen_expression::DateValue::read_in(text, self.tz);
        if seen.len() < Self::LIMIT {
            seen.insert(Box::from(text), value.clone());
        }
        value
    }
}

#[derive(Clone)]
pub(crate) enum DatesAt {
    Entity(Arc<str>, usize),
    Items(Arc<str>, usize),
    Property(Arc<Property>, usize),
}

#[derive(Clone)]
enum Segment {
    Key(Symbol),
    Name(Arc<str>),
    Index(usize),
}

impl Segment {
    fn rank(&self) -> Result<usize, &str> {
        match self {
            Segment::Index(index) => Ok(*index),
            Segment::Key(key) => Err(key.as_ref()),
            Segment::Name(name) => Err(name),
        }
    }
}

struct InputValidator<'a> {
    entities: &'a Entities,
    dictionaries: &'a HashMap<Arc<str>, Arc<DictionaryIr>>,
    ref_pools: Option<&'a RefPoolIndex>,
    errors: Vec<InputValidationError>,
    places: smallvec::SmallVec<[smallvec::SmallVec<[Segment; 4]>; 2]>,
    depth: usize,
    path: smallvec::SmallVec<[Segment; 8]>,
}

impl InputValidator<'_> {
    const REMEMBERED: usize = 8192;

    fn rendered(&self) -> String {
        let mut out = String::new();
        for (i, segment) in self.path.iter().enumerate() {
            match segment {
                Segment::Key(key) => {
                    if i > 0 {
                        out.push('.');
                    }
                    out.push_str(key.as_ref());
                }
                Segment::Name(name) => {
                    out.push('.');
                    out.push_str(name);
                }
                Segment::Index(index) => {
                    out.push('[');
                    out.push_str(&index.to_string());
                    out.push(']');
                }
            }
        }
        out
    }

    fn sorted(&mut self) -> Vec<InputValidationError> {
        let errors = std::mem::take(&mut self.errors);
        let places = &self.places;
        if places.windows(2).all(|pair| {
            pair[0]
                .iter()
                .map(Segment::rank)
                .le(pair[1].iter().map(Segment::rank))
        }) {
            return errors;
        }
        let mut pairs: Vec<_> = places.iter().zip(errors).collect();
        pairs
            .sort_by(|(a, _), (b, _)| a.iter().map(Segment::rank).cmp(b.iter().map(Segment::rank)));
        pairs.into_iter().map(|(_, error)| error).collect()
    }

    fn fail(&mut self, expected: String, got: String) {
        let path = self.rendered();
        self.places.push(self.path.iter().cloned().collect());
        self.errors.push(InputValidationError {
            path,
            expected,
            got,
        });
    }

    fn validate_entity(&mut self, value: &Variable, entity_name: &str) {
        if self.depth >= MAX_RECURSION_DEPTH {
            self.fail(
                format!("entity nesting within {MAX_RECURSION_DEPTH} levels"),
                "deeper".into(),
            );
            return;
        }
        let Some(obj) = value.as_object() else {
            self.fail(format!("object ({entity_name})"), value.type_name().into());
            return;
        };
        let entities = self.entities;
        let Some(dm) = entities.get(entity_name) else {
            return;
        };

        self.depth += 1;
        for (key, val) in obj.borrow().iter() {
            if matches!(val, Variable::Null) {
                continue;
            }
            let Some(prop) = dm.get(key.as_str()) else {
                continue;
            };
            self.path.push(Segment::Name(prop.name.clone()));
            if prop.array {
                self.validate_array_of_property(val, prop);
            } else {
                self.validate_kind(val, &prop.kind);
            }
            self.path.pop();
        }
        self.depth -= 1;
    }

    fn validate_global(&mut self, value: &Variable, prop: &Property) {
        if prop.array {
            self.validate_array_of_property(value, prop);
        } else {
            self.validate_kind(value, &prop.kind);
        }
    }

    fn validate_array_of_property(&mut self, value: &Variable, prop: &Property) {
        let Some(arr) = value.as_array() else {
            self.fail(format!("array of {}", prop.kind), value.type_name().into());
            return;
        };
        for (i, item) in arr.borrow().iter().enumerate() {
            if matches!(item, Variable::Null) {
                continue;
            }
            self.path.push(Segment::Index(i));
            self.validate_kind(item, &prop.kind);
            self.path.pop();
        }
    }

    fn validate_array_of_entity(&mut self, value: &Variable, entity_name: &str) {
        let Some(arr) = value.as_array() else {
            self.fail(format!("array of {entity_name}"), value.type_name().into());
            return;
        };
        for (i, item) in arr.borrow().iter().enumerate() {
            if matches!(item, Variable::Null) {
                continue;
            }
            self.path.push(Segment::Index(i));
            self.validate_entity(item, entity_name);
            self.path.pop();
        }
    }

    fn validate_kind(&mut self, value: &Variable, kind: &PropertyTypeIr) {
        let ok = match kind {
            PropertyTypeIr::String => matches!(value, Variable::String(_)),
            PropertyTypeIr::Enum(values) => {
                self.validate_enum(value, values);
                return;
            }
            PropertyTypeIr::Number => matches!(value, Variable::Number(_)),
            PropertyTypeIr::Boolean => matches!(value, Variable::Bool(_)),
            PropertyTypeIr::Date => match value {
                Variable::String(text) => text.is_empty() || zen_expression::DateValue::valid(text),
                other => zen_expression::DateValue::is(other),
            },
            PropertyTypeIr::Reference { target } => {
                self.validate_reference(value, target);
                return;
            }
            PropertyTypeIr::Relationship { target } => {
                if !self.entities.contains_key(target) {
                    if let Some(dict) = self.dictionaries.get(target) {
                        let values: Vec<Arc<str>> = dict.values().cloned().collect();
                        self.validate_enum(value, &values);
                        return;
                    }
                }
                self.validate_entity(value, target);
                return;
            }
        };
        if !ok {
            self.fail(kind.to_string(), value.type_name().into());
        }
    }

    fn validate_enum(&mut self, value: &Variable, values: &[Arc<str>]) {
        let Some(s) = value.as_rc_str() else {
            self.fail(
                format!(
                    "one of {}",
                    values
                        .iter()
                        .map(|v| format!("'{v}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                value.type_name().into(),
            );
            return;
        };
        if !values.iter().any(|v| v.as_ref() == s.as_ref()) {
            self.fail(
                format!(
                    "one of {}",
                    values
                        .iter()
                        .map(|v| format!("'{v}'"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                format!("'{s}'"),
            );
        }
    }

    fn validate_reference(&mut self, value: &Variable, target: &Arc<str>) {
        let Some(id) = value.as_rc_str() else {
            self.fail(
                format!("reference id (string → {target})"),
                value.type_name().into(),
            );
            return;
        };
        if !self
            .ref_pools
            .is_some_and(|pools| pools.contains(target, &id))
        {
            self.fail(
                format!("reference id present in '{target}' pool"),
                format!("'{id}' (not found)"),
            );
        }
    }
}

struct Sureness<'s> {
    schema: &'s InputSchema,
    timezone: zen_expression::context::Timezone,
    dates: RefCell<HashMap<Box<str>, bool>>,
}

impl Sureness<'_> {
    fn reads(&self, text: &str) -> bool {
        zen_expression::DateValue::reading(self.timezone, |read| read(text.as_bytes()).is_some())
    }

    fn number(column: &zen_expression::lane::Column) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        matches!(
            column.values,
            Values::Dec(_)
                | Values::Scaled { .. }
                | Values::I64(_)
                | Values::F64(_)
                | Values::Decimal128(_)
                | Values::Float64(_)
                | Values::Dict {
                    values: Dictionary::Scaled { .. },
                    ..
                }
        )
    }

    fn string(column: &zen_expression::lane::Column) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        matches!(
            column.values,
            Values::Utf8 { .. }
                | Values::Text { .. }
                | Values::LargeUtf8 { .. }
                | Values::Strs(_)
                | Values::Temporal(_)
                | Values::Dict {
                    values: Dictionary::Text { .. },
                    ..
                }
        )
    }

    fn boolean(column: &zen_expression::lane::Column) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        matches!(
            column.values,
            Values::Bool { .. }
                | Values::Dict {
                    values: Dictionary::Bool { .. },
                    ..
                }
        )
    }

    fn scalar(&self, kind: &Scalar, column: &Column<'_>, at: usize) -> bool {
        use crate::compiled::leaf::Shape;
        if !column.valid(at) {
            return true;
        }
        match kind {
            Scalar::Number => {
                Self::number(column)
                    || matches!(Shape::column(*column, at), Shape::Number | Shape::Null)
            }
            Scalar::String => {
                Self::string(column)
                    || matches!(Shape::column(*column, at), Shape::String | Shape::Null)
            }
            Scalar::Boolean => {
                Self::boolean(column)
                    || matches!(Shape::column(*column, at), Shape::Boolean | Shape::Null)
            }
            Scalar::OneOf(values) => match Shape::column(*column, at) {
                Shape::Null => true,
                Shape::String => column.text(at).is_some_and(|text| values.contains(text)),
                _ => false,
            },
            Scalar::Date if Self::string(column) => column
                .text(at)
                .is_none_or(|text| text.is_empty() || self.reads(text)),
            Scalar::Date => match column.values {
                Values::Any(values) => match values.get(at) {
                    None | Some(Variable::Null) => true,
                    Some(Variable::String(text)) => text.is_empty() || self.reads(text),
                    Some(other) => zen_expression::DateValue::is(other),
                },
                Values::Date(_) => true,
                _ => column.null(at),
            },
        }
    }

    fn loose_items(&self, prop: &Property, value: &Variable) -> bool {
        let primitive = |item: &Variable| match (&prop.kind, item) {
            (_, Variable::Null) => Some(true),
            (PropertyTypeIr::String, item) => Some(matches!(item, Variable::String(_))),
            (PropertyTypeIr::Number, item) => Some(matches!(item, Variable::Number(_))),
            (PropertyTypeIr::Boolean, item) => Some(matches!(item, Variable::Bool(_))),
            (PropertyTypeIr::Reference { .. }, _) => Some(false),
            _ => None,
        };
        if let Variable::Array(items) = value {
            if let Some(all) = items
                .borrow()
                .iter()
                .try_fold(true, |all, item| primitive(item).map(|ok| all && ok))
            {
                return all;
            }
        }
        match value {
            Variable::Null => return true,
            Variable::Array(items)
                if items
                    .borrow()
                    .iter()
                    .all(|item| Self::shallow(item, MAX_RECURSION_DEPTH / 2)) => {}
            _ => return false,
        }
        if let Variable::Array(items) = value {
            let mut known = Some(true);
            for item in items.borrow().iter() {
                if matches!(item, Variable::Null) {
                    continue;
                }
                match self.fits(&prop.kind, item, 0) {
                    Some(true) => {}
                    Some(false) => return false,
                    None => {
                        known = None;
                        break;
                    }
                }
            }
            return known.unwrap_or(false);
        }
        false
    }

    fn date_fits(&self, text: &str) -> bool {
        let mut seen = self.dates.borrow_mut();
        if let Some(known) = seen.get(text) {
            return *known;
        }
        let known = zen_expression::DateValue::valid(text);
        if seen.len() < InputValidator::REMEMBERED {
            seen.insert(Box::from(text), known);
        }
        known
    }

    fn fits(&self, kind: &PropertyTypeIr, value: &Variable, depth: usize) -> Option<bool> {
        let named =
            |known: &dyn Fn(&str) -> bool| value.as_rc_str().is_some_and(|text| known(&text));
        Some(match kind {
            PropertyTypeIr::String => matches!(value, Variable::String(_)),
            PropertyTypeIr::Number => matches!(value, Variable::Number(_)),
            PropertyTypeIr::Boolean => matches!(value, Variable::Bool(_)),
            PropertyTypeIr::Enum(values) => {
                named(&|text| values.iter().any(|v| v.as_ref() == text))
            }
            PropertyTypeIr::Date => match value {
                Variable::String(text) => text.is_empty() || self.date_fits(text),
                other => zen_expression::DateValue::is(other),
            },
            PropertyTypeIr::Reference { .. } => return None,
            PropertyTypeIr::Relationship { target } => {
                match (
                    self.schema.entities.contains_key(target),
                    self.schema.dictionaries.get(target),
                ) {
                    (false, Some(dict)) => named(&|text| dict.values().any(|v| v.as_ref() == text)),
                    _ => self.entity_fits(target, value, depth)?,
                }
            }
        })
    }

    fn entity_fits(&self, target: &str, value: &Variable, depth: usize) -> Option<bool> {
        if depth >= MAX_RECURSION_DEPTH {
            return Some(false);
        }
        let Some(object) = value.as_object() else {
            return Some(false);
        };
        let Some(model) = self.schema.entities.get(target) else {
            return Some(true);
        };
        for (key, value) in object.borrow().iter() {
            if matches!(value, Variable::Null) {
                continue;
            }
            let Some(prop) = model.get(key.as_str()) else {
                continue;
            };
            let fits = match (prop.array, value.as_array()) {
                (false, _) => self.fits(&prop.kind, value, depth + 1)?,
                (true, None) => false,
                (true, Some(items)) => {
                    let mut all = true;
                    for item in items.borrow().iter() {
                        if matches!(item, Variable::Null) {
                            continue;
                        }
                        if !self.fits(&prop.kind, item, depth + 1)? {
                            all = false;
                            break;
                        }
                    }
                    all
                }
            };
            if !fits {
                return Some(false);
            }
        }
        Some(true)
    }

    fn shallow(value: &Variable, limit: usize) -> bool {
        if limit == 0 {
            return false;
        }
        match value {
            Variable::Object(map) => map.borrow().values().all(|v| Self::shallow(v, limit - 1)),
            Variable::Array(items) => items.borrow().iter().all(|v| Self::shallow(v, limit - 1)),
            _ => true,
        }
    }

    // Successful validation also reports whether every stored member
    // is scalar. The nesting walk includes undeclared keys and counts
    // even an empty nested array or object as another level.
    fn loose(&self, target: &str, value: &Variable) -> Option<bool> {
        const SHALLOW: usize = MAX_RECURSION_DEPTH / 2;
        fn nesting(value: &Variable, depth: usize) -> usize {
            if depth > SHALLOW {
                return depth;
            }
            match value {
                Variable::Object(map) => map
                    .borrow()
                    .values()
                    .map(|v| nesting(v, depth + 1))
                    .max()
                    .unwrap_or(depth + 1),
                Variable::Array(items) => items
                    .borrow()
                    .iter()
                    .map(|v| nesting(v, depth + 1))
                    .max()
                    .unwrap_or(depth + 1),
                _ => depth,
            }
        }
        let depth = match value {
            Variable::Null => return Some(true),
            Variable::Object(_) => nesting(value, 0),
            _ => return None,
        };
        (depth <= SHALLOW && self.entity_fits(target, value, 0)?).then_some(depth == 1)
    }

    fn pool(&self, target: &str, value: &Variable) -> Option<bool> {
        match value {
            Variable::Null => Some(true),
            Variable::Array(items) => {
                let mut flat = true;
                for item in items.borrow().iter() {
                    flat &= self.loose(target, item)?;
                }
                Some(flat)
            }
            _ => None,
        }
    }

    fn merged(into: &mut Option<Vec<bool>>, found: Option<Vec<bool>>) {
        match (into.as_mut(), found) {
            (_, None) => {}
            (None, found) => *into = found,
            (Some(bad), Some(found)) => bad
                .iter_mut()
                .zip(found)
                .for_each(|(bad, found)| *bad |= found),
        }
    }

    fn kept(bad: Vec<bool>) -> Option<Vec<bool>> {
        bad.contains(&true).then_some(bad)
    }

    fn typed(check: &Check, column: Column<'_>) -> bool {
        match (check, column.values) {
            (Check::Linked, _) => true,
            (Check::Scalar(Scalar::Number), _) => Self::number(&column),
            (Check::Scalar(Scalar::String), _) => Self::string(&column),
            (Check::Scalar(Scalar::Boolean), _) => Self::boolean(&column),
            (Check::Scalar(Scalar::Date), Values::Date(_)) => true,
            (Check::Struct(members), Values::Struct { fields, .. }) => members
                .iter()
                .all(|(i, check)| Self::typed(check, fields[*i].1)),
            (Check::Items(item), Values::List { child, .. }) => Self::typed(item, child.column()),
            (Check::Codes(value), Values::Dict { values, .. }) => {
                Self::typed(value, values.column())
            }
            _ => false,
        }
    }

    fn single(&self, check: &Check, column: Column<'_>, row: usize) -> bool {
        if !column.valid(row) {
            return true;
        }
        match check {
            Check::Row => false,
            Check::Linked => true,
            Check::Pool(target) => match column.values {
                Values::Any(values) => values
                    .get(row)
                    .is_none_or(|v| self.pool(target, v).is_some()),
                _ => column.null(row),
            },
            Check::Scalar(kind) => self.scalar(kind, &column, row),
            Check::Object(target) => match column.values {
                Values::Any(values) => values
                    .get(row)
                    .is_none_or(|v| self.loose(target, v).is_some()),
                _ => column.null(row),
            },
            Check::Array(prop) => match column.values {
                Values::Any(values) => values.get(row).is_none_or(|v| self.loose_items(prop, v)),
                _ => column.null(row),
            },
            Check::Struct(members) => {
                let Values::Struct { fields, .. } = column.values else {
                    return false;
                };
                members
                    .iter()
                    .all(|(slot, check)| self.single(check, fields[*slot].1, row))
            }
            Check::Items(item) => {
                let Values::List { child, .. } = column.values else {
                    return false;
                };
                column.list_range(row).is_none_or(|(a, b)| {
                    Census::domain("policy list items selected", b - a, 0);
                    (a..b).all(|i| self.single(item, child.column(), i))
                })
            }
            Check::Codes(value) => {
                let Values::Dict { values, .. } = column.values else {
                    return false;
                };
                column
                    .code(row)
                    .is_none_or(|code| self.single(value, values.column(), code))
            }
        }
    }

    fn doubts(&self, check: &Check, column: Column<'_>, len: usize) -> Option<Vec<bool>> {
        match (check, column.values) {
            (Check::Struct(members), Values::Struct { fields, .. })
                if column.validity.is_none() =>
            {
                let mut bad = None;
                for (slot, check) in members.iter() {
                    Self::merged(&mut bad, self.doubts(check, fields[*slot].1, len));
                }
                bad
            }
            _ if Self::typed(check, column) => None,
            (Check::Scalar(Scalar::Date), _) if Self::string(&column) => {
                let bad = zen_expression::DateValue::reading(self.timezone, |read| {
                    (0..len)
                        .map(|at| {
                            column.valid(at)
                                && !column
                                    .bytes(at)
                                    .is_some_and(|bytes| bytes.is_empty() || read(bytes).is_some())
                        })
                        .collect()
                });
                Self::kept(bad)
            }
            (Check::Codes(value), Values::Dict { values, .. }) => {
                // A tiny selection can borrow an enormous dictionary.
                // Allocate only for codes reached from this tile.
                let coded = values.column();
                let mut known = HashMap::new();
                Self::kept(
                    (0..len)
                        .map(|row| {
                            if !column.valid(row) {
                                return false;
                            }
                            let Some(code) = column.code(row) else {
                                return false;
                            };
                            *known.entry(code).or_insert_with(|| {
                                Census::domain("policy dictionary codes inspected", 1, 0);
                                !self.single(value, coded, code)
                            })
                        })
                        .collect(),
                )
            }
            // A list can be a window into another parent's backing column.
            // single follows only valid spans and their nested children.
            _ => Self::kept(
                (0..len)
                    .map(|row| !self.single(check, column, row))
                    .collect(),
            ),
        }
    }
}

// Only structural operations are specialized. An I64 can be replaced by
// text or dynamic objects without changing the raw descriptor. Primitive
// checks therefore inspect the current column, including dictionary values.
enum Scalar {
    Number,
    String,
    Boolean,
    Date,
    OneOf(HashSet<Key>),
}

enum Check {
    Row,
    // Only the matching executable field can take this responsibility.
    // The bound reference guard checks shape, element types and membership.
    Linked,
    Pool(Key),
    Scalar(Scalar),
    Object(Key),
    Array(Arc<Property>),
    Struct(Box<[(usize, Check)]>),
    Items(Box<Check>),
    Codes(Box<Check>),
}

#[derive(Default)]
pub(super) struct SchemaChecks {
    direct: Vec<(ColumnSlot, Key, Check)>,
    repeated: Vec<Box<[(ColumnSlot, Option<Check>)]>>,
}

// Borrowed only between admission and reference selection. Layouts
// cannot retain this evidence across invocations or across edits.
#[derive(Default)]
pub(super) struct FlatPools<'a>(smallvec::SmallVec<[&'a [Variable]; 2]>);

impl FlatPools<'_> {
    pub(super) fn covers(&self, column: Column<'_>) -> bool {
        column.validity.is_none()
            && matches!(column.values, Values::Any(cells)
                if self.0.iter().any(|&checked| std::ptr::eq(checked, cells)))
    }
}

impl InputSchema {
    fn object(
        &self,
        target: &Key,
        column: Column<'_>,
        linked: Option<&super::references::Bound>,
    ) -> Check {
        if let Values::Dict { values, .. } = column.values {
            return Check::Codes(Box::new(self.object(target, values.column(), None)));
        }
        let (Values::Struct { fields, .. }, Some(model)) =
            (column.values, self.entities.get(target))
        else {
            return Check::Object(target.clone());
        };
        Census::domain("policy schema members bound", fields.len(), 0);
        Check::Struct(
            fields
                .iter()
                .enumerate()
                .filter_map(|(index, (name, field))| {
                    let prop = model.get(*name)?;
                    if linked.is_some_and(|links| links.covers(Some(target), name, prop)) {
                        return Some((index, Check::Linked));
                    }
                    Some((index, self.property(prop, prop.array, *field)))
                })
                .collect(),
        )
    }

    fn property(&self, prop: &Arc<Property>, array: bool, column: Column<'_>) -> Check {
        if let Values::Dict { values, .. } = column.values {
            return Check::Codes(Box::new(self.property(prop, array, values.column())));
        }
        if array {
            return match column.values {
                Values::List { child, .. } => {
                    Check::Items(Box::new(self.property(prop, false, child.column())))
                }
                _ => Check::Array(prop.clone()),
            };
        }
        match &prop.kind {
            PropertyTypeIr::Relationship { target } if self.entities.contains_key(target) => {
                self.object(target, column, None)
            }
            PropertyTypeIr::Relationship { target } => match self.dictionaries.get(target) {
                Some(dict) => Check::Scalar(Scalar::OneOf(dict.values().cloned().collect())),
                None => Check::Row,
            },
            PropertyTypeIr::Enum(values) => {
                Check::Scalar(Scalar::OneOf(values.iter().cloned().collect()))
            }
            PropertyTypeIr::String => Check::Scalar(Scalar::String),
            PropertyTypeIr::Number => Check::Scalar(Scalar::Number),
            PropertyTypeIr::Boolean => Check::Scalar(Scalar::Boolean),
            PropertyTypeIr::Date => Check::Scalar(Scalar::Date),
            PropertyTypeIr::Reference { .. } => Check::Row,
        }
    }

    fn owner<'p>(&self, property: &'p Property) -> Option<&'p Key> {
        match &property.kind {
            PropertyTypeIr::Relationship { target }
                if !property.array && self.entities.contains_key(target) =>
            {
                Some(target)
            }
            _ => None,
        }
    }

    fn path(
        &self,
        path: &str,
        column: Column<'_>,
        links: &super::references::Bound,
    ) -> Option<Check> {
        let mut segments = path.split('.').peekable();
        let first = segments.next()?;
        if let Some(target) = self.ref_targets.get(first) {
            return Some(if segments.peek().is_some() {
                Check::Row
            } else if let Some(child) = column.items() {
                // Keep dictionary code checks at their outer position.
                if matches!(column.values, Values::List { .. }) {
                    Check::Items(Box::new(self.object(target, child, None)))
                } else {
                    Check::Row
                }
            } else {
                Check::Pool(target.clone())
            });
        }
        let mut entity = match self.roots.get(first) {
            Some(root) => root,
            None => {
                let prop = self.globals.get(first)?;
                if segments.peek().is_none() {
                    if links.covers(None, path, prop) {
                        return Some(Check::Linked);
                    }
                    return Some(self.property(prop, prop.array, column));
                }
                let Some(owner) = self.owner(prop) else {
                    return Some(Check::Row);
                };
                owner
            }
        };
        while let Some(segment) = segments.next() {
            let Some(model) = self.entities.get(entity) else {
                return Some(Check::Row);
            };
            let prop = model.get(segment)?;
            if segments.peek().is_none() {
                if links.covers(None, path, prop) {
                    return Some(Check::Linked);
                }
                return Some(self.property(prop, prop.array, column));
            }
            let Some(owner) = self.owner(prop) else {
                return Some(Check::Row);
            };
            entity = owner;
        }
        Some(self.object(entity, column, Some(links)))
    }

    pub(super) fn bind(
        &self,
        raw: &RawLayout<'_>,
        columns: &Columns<'_>,
        links: &super::references::Bound,
    ) -> SchemaChecks {
        let mut checks = SchemaChecks::default();
        if !self.has_paths() && self.ref_targets.is_empty() {
            return checks;
        }
        Census::domain("policy schema paths bound", columns.len(), 0);
        for (slot, path) in raw.columns() {
            if raw.first(path) != Some(slot) {
                continue;
            }
            let depth = path.bytes().filter(|&b| b == b'.').count() + 1;
            let bind = |slot: ColumnSlot| {
                let column = slot.read(columns);
                if depth + nesting(column) > MAX_RECURSION_DEPTH / 2 {
                    Some(Check::Row)
                } else {
                    self.path(path, column, links)
                }
            };
            if let Some(slots) = raw.repeated(path) {
                let group: Box<[_]> = slots.iter().map(|&slot| (slot, bind(slot))).collect();
                if group.iter().any(|(_, check)| check.is_some()) {
                    checks.repeated.push(group);
                }
            } else if let Some(check) = bind(slot) {
                checks.direct.push((slot, Key::from(path), check));
            }
        }
        checks
    }

    pub(super) fn admit<'a>(
        &self,
        checks: &SchemaChecks,
        columns: &Columns<'a>,
        timezone: zen_expression::context::Timezone,
        sure: &mut [bool],
    ) -> FlatPools<'a> {
        let mut pools = FlatPools::default();
        let sureness = Sureness {
            schema: self,
            timezone,
            dates: RefCell::new(HashMap::new()),
        };
        for (slot, path, check) in &checks.direct {
            let column = slot.read(columns);
            let mut dropped = 0;
            match (check, column.values) {
                (Check::Pool(target), Values::Any(values))
                    if column.validity.is_none() && values.len() == sure.len() =>
                {
                    let mut flat = true;
                    for (value, keep) in values.iter().zip(sure.iter_mut()) {
                        match sureness.pool(target, value) {
                            Some(plain) => flat &= plain,
                            None => {
                                flat = false;
                                dropped += usize::from(*keep);
                                *keep = false;
                            }
                        }
                    }
                    if flat {
                        pools.0.push(values);
                    }
                }
                _ => {
                    let Some(bad) = sureness.doubts(check, column, columns.rows) else {
                        continue;
                    };
                    for (keep, bad) in sure.iter_mut().zip(bad) {
                        if *keep && bad {
                            *keep = false;
                            dropped += 1;
                        }
                    }
                }
            }
            if dropped > 0 && Census::on() {
                Census::record(
                    format!("policy unsure | schema | {path} | {:?}", column.kind()),
                    dropped,
                    0,
                );
            }
        }
        // An earlier declaration is invisible where a later one won.
        // Follow only the winning scalars and item spans, including when
        // that declaration is present null or has a different shape.
        if !checks.repeated.is_empty() {
            let mut seen = vec![0; columns.rows.div_ceil(64)];
            for group in &checks.repeated {
                seen.fill(0);
                for (slot, check) in group {
                    let column = slot.read(columns);
                    let dynamic = check.as_ref().filter(|c| !Sureness::typed(c, column));
                    for (row, keep) in sure.iter_mut().enumerate() {
                        if *keep && !Bits::get(&seen, row) && column.valid(row) {
                            Bits::on(&mut seen, row);
                            if let Some(check) = dynamic {
                                *keep = sureness.single(check, column, row);
                            }
                        }
                    }
                }
            }
        }
        pools
    }
}

// The ordered input guard records every structural wrapper. Count them
// only while linking and retain a conservative limit for dynamic values.
fn nesting(column: Column<'_>) -> usize {
    match column.values {
        Values::Struct { fields, .. } => {
            1 + fields
                .iter()
                .map(|(_, field)| nesting(*field))
                .max()
                .unwrap_or(0)
        }
        Values::List { child, .. } => 1 + nesting(child.column()),
        Values::Dict { values, .. } => nesting(values.column()),
        _ => 0,
    }
}
