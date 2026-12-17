use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use ahash::{HashMap, HashMapExt, HashSet};
use zen_expression::variable::Variable;

use crate::compiled::host::input::dates::DeclaredDates;
use crate::compiled::leaf::Dating;
use crate::policy::ir::{DataModelIr, DictionaryIr, Property, PropertyTypeIr};
use crate::policy::MAX_RECURSION_DEPTH;
use crate::workspace::db::Db;
use crate::workspace::types::InputValidationError;
use zen_types::symbol::Symbol;

impl InputSchema {
    pub(crate) fn of(db: &Db, policy_path: &str) -> InputSchema {
        let entities = db.visible_entities(policy_path);
        let globals = Self::visible_globals(db, policy_path);
        let visible_dms = Self::visible_data_models(db, policy_path);
        let (roots, ref_targets) =
            DataModelIr::classify_roots(visible_dms.iter().map(|dm| dm.as_ref()));
        let dated = InputSchema::dated(&entities);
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

    fn visible_globals(db: &Db, policy_path: &str) -> HashMap<Arc<str>, Property> {
        let visible = db.visible_policies(policy_path);
        let mut sorted: Vec<Arc<str>> = visible.iter().cloned().collect();
        sorted.sort();
        let mut out: HashMap<Arc<str>, Property> = HashMap::new();
        for pp in &sorted {
            let Some(parsed) = db.parsed(pp) else {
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
    entities: Arc<HashMap<Arc<str>, Arc<DataModelIr>>>,
    globals: HashMap<Arc<str>, Property>,
    roots: HashSet<Arc<str>>,
    ref_targets: HashSet<Arc<str>>,
    dated: Arc<HashSet<Arc<str>>>,
    dictionaries: HashMap<Arc<str>, Arc<DictionaryIr>>,
}

impl InputSchema {
    pub(crate) fn validate(&self, input: &Variable) -> Vec<InputValidationError> {
        let ref_pools = RefIds::of(input, &self.ref_targets);
        let mut validator = InputValidator {
            entities: &self.entities,
            dictionaries: &self.dictionaries,
            ref_pools: &ref_pools,
            errors: Vec::new(),
            places: smallvec::SmallVec::new(),
            depth: 0,
            path: smallvec::SmallVec::new(),
            dates: None,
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

    pub(crate) fn convert_dates(
        &self,
        input: &Variable,
        tz: zen_expression::context::Timezone,
    ) -> Option<Variable> {
        self.convert_input(input, &DateTexts::plain(tz))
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

    pub(crate) fn rootless(&self) -> bool {
        self.roots.is_empty()
            && self.globals.is_empty()
            && self.ref_targets.is_empty()
            && !self.entities.is_empty()
    }

    pub(crate) fn anchor(&self, name: &str) -> bool {
        self.root(name) || self.globals.contains_key(name) || self.ref_targets.contains(name)
    }

    pub(crate) fn root(&self, name: &str) -> bool {
        self.roots.contains(name)
    }

    pub(crate) fn single(&self, path: &str) -> bool {
        let related = |property: &Property| match &property.kind {
            PropertyTypeIr::Relationship { target }
                if !property.array && self.entities.contains_key(target) =>
            {
                Some(target.clone())
            }
            _ => None,
        };
        let mut segments = path.split('.');
        let Some(first) = segments.next() else {
            return false;
        };
        let (mut entity, mut steps): (Arc<str>, usize) = if self.ref_targets.contains(first) {
            return false;
        } else if self.roots.contains(first) {
            (Arc::from(first), 0)
        } else {
            match self.globals.get(first).and_then(related) {
                Some(target) => (target, 1),
                None => return false,
            }
        };
        for segment in segments {
            let Some(target) = self
                .entities
                .get(&entity)
                .and_then(|model| model.properties.iter().find(|p| *p.name == *segment))
                .and_then(related)
            else {
                return false;
            };
            entity = target;
            steps += 1;
        }
        steps > 0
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

    pub(crate) fn dates_within(&self, path: &str, field: &str) -> Option<DatesAt> {
        self.dates_along(path.split('.').chain(field.split('.')))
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
    entities: &'s HashMap<Arc<str>, Arc<DataModelIr>>,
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
            let property = model.properties.iter().find(|p| *p.name == *key)?;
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
        let property = model.properties.iter().find(|p| *p.name == *segment)?;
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
    entities: Arc<HashMap<Arc<str>, Arc<DataModelIr>>>,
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
}

impl Dating for DatingAt {
    fn convert(&self, value: &Variable) -> Option<Variable> {
        self.dates().convert_at(&self.at, value, &self.texts)
    }

    fn zone(&self) -> Option<zen_expression::context::Timezone> {
        match &self.at {
            DatesAt::Property(property, _)
                if !property.array && matches!(property.kind, PropertyTypeIr::Date) =>
            {
                Some(self.texts.tz)
            }
            _ => None,
        }
    }

    fn within(&self, field: &str) -> Option<Rc<dyn Dating>> {
        let listed = match &self.at {
            DatesAt::Items(..) => true,
            DatesAt::Property(property, _) => property.array,
            DatesAt::Entity(..) => false,
        };
        let dates = self.dates();
        let at = dates
            .step(&self.at, field)
            .filter(|at| listed && dates.holds(at))?;
        Some(Rc::new(DatingAt {
            entities: self.entities.clone(),
            dated: self.dated.clone(),
            at,
            texts: self.texts.clone(),
        }))
    }
}

pub(crate) struct DateTexts {
    tz: zen_expression::context::Timezone,
    seen: Option<RefCell<HashMap<Box<str>, Option<Variable>>>>,
}

impl DateTexts {
    const LIMIT: usize = 8192;

    fn plain(tz: zen_expression::context::Timezone) -> Self {
        Self { tz, seen: None }
    }

    pub(crate) fn remembered(tz: zen_expression::context::Timezone) -> Self {
        Self {
            tz,
            seen: Some(RefCell::new(HashMap::new())),
        }
    }

    pub(crate) fn read(&self, text: &str) -> Option<Variable> {
        let Some(seen) = &self.seen else {
            return zen_expression::DateValue::read_in(text, self.tz);
        };
        let mut seen = seen.borrow_mut();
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

pub(crate) enum DatesAt {
    Entity(Arc<str>, usize),
    Items(Arc<str>, usize),
    Property(Property, usize),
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
    entities: &'a HashMap<Arc<str>, Arc<DataModelIr>>,
    dictionaries: &'a HashMap<Arc<str>, Arc<DictionaryIr>>,
    ref_pools: &'a RefIds,
    errors: Vec<InputValidationError>,
    places: smallvec::SmallVec<[smallvec::SmallVec<[Segment; 4]>; 2]>,
    depth: usize,
    path: smallvec::SmallVec<[Segment; 8]>,
    dates: Option<&'a RefCell<HashMap<Box<str>, bool>>>,
}

impl InputValidator<'_> {
    const REMEMBERED: usize = 8192;

    fn date(&self, text: &str) -> bool {
        let Some(seen) = self.dates else {
            return zen_expression::DateValue::valid(text);
        };
        let mut seen = seen.borrow_mut();
        if let Some(known) = seen.get(text) {
            return *known;
        }
        let known = zen_expression::DateValue::valid(text);
        if seen.len() < Self::REMEMBERED {
            seen.insert(Box::from(text), known);
        }
        known
    }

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
        let Some(dm) = self.entities.get(entity_name) else {
            return;
        };

        self.depth += 1;
        let dm_props = dm.clone();
        for (key, val) in obj.borrow().iter() {
            if matches!(val, Variable::Null) {
                continue;
            }
            let Some(prop) = dm_props.properties.iter().find(|p| {
                let (name, key) = (p.name.as_bytes(), key.as_str().as_bytes());
                name.len() == key.len() && name.first() == key.first() && name == key
            }) else {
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
                Variable::String(text) => text.is_empty() || self.date(text),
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
        if !self.ref_pools.contains(target, &id) {
            self.fail(
                format!("reference id present in '{target}' pool"),
                format!("'{id}' (not found)"),
            );
        }
    }
}

#[derive(Default)]
struct RefIds(Vec<(Arc<str>, Ids)>);

enum Ids {
    Few(Vec<Rc<str>>),
    Many(HashSet<Rc<str>>),
}

impl RefIds {
    const FEW: usize = 16;

    fn of(input: &Variable, targets: &HashSet<Arc<str>>) -> Self {
        Self(
            targets
                .iter()
                .map(|target| {
                    let ids: Vec<Rc<str>> = input
                        .dot(target.as_ref())
                        .and_then(|pool| pool.as_array())
                        .map(|items| {
                            items
                                .borrow()
                                .iter()
                                .filter_map(|item| item.dot("id")?.as_rc_str())
                                .collect()
                        })
                        .unwrap_or_default();
                    let ids = match ids.len() > Self::FEW {
                        true => Ids::Many(ids.into_iter().collect()),
                        false => Ids::Few(ids),
                    };
                    (target.clone(), ids)
                })
                .collect(),
        )
    }

    fn contains(&self, target: &str, id: &str) -> bool {
        self.0
            .iter()
            .find(|(name, _)| name.as_ref() == target)
            .is_some_and(|(_, ids)| match ids {
                Ids::Few(ids) => ids.iter().any(|known| known.as_ref() == id),
                Ids::Many(ids) => ids.contains(id),
            })
    }
}

struct Sureness<'s> {
    schema: &'s InputSchema,
    rows: usize,
    sure: Vec<bool>,
    resolved: bool,
    dates: RefCell<HashMap<Box<str>, bool>>,
}

impl Sureness<'_> {
    fn number(column: &zen_expression::lane::Column) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        matches!(
            column.values,
            Values::Dec(_)
                | Values::Scaled { .. }
                | Values::I64(_)
                | Values::F64(_)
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

    fn scalar(
        &self,
        kind: &PropertyTypeIr,
        column: &zen_expression::lane::Column,
        at: usize,
    ) -> bool {
        if !column.valid(at) {
            return true;
        }
        match kind {
            PropertyTypeIr::Number => {
                Self::number(column)
                    || matches!(column.variable(at), Variable::Number(_) | Variable::Null)
            }
            PropertyTypeIr::String => {
                Self::string(column)
                    || matches!(column.variable(at), Variable::String(_) | Variable::Null)
            }
            PropertyTypeIr::Boolean => {
                Self::boolean(column)
                    || matches!(column.variable(at), Variable::Bool(_) | Variable::Null)
            }
            PropertyTypeIr::Enum(values) if Self::string(column) => {
                column
                    .bytes(at)
                    .is_some_and(|bytes| values.iter().any(|v| v.as_bytes() == bytes))
                    || column
                        .text(at)
                        .is_none_or(|text| values.iter().any(|v| v.as_ref() == text))
            }
            PropertyTypeIr::Enum(values) => match column.variable(at) {
                Variable::Null => true,
                Variable::String(s) => values.iter().any(|v| v.as_ref() == s.as_str()),
                _ => false,
            },
            PropertyTypeIr::Relationship { target } => self.objects(target, column, at),
            PropertyTypeIr::Date if Self::string(column) => column
                .text(at)
                .is_none_or(|text| text.is_empty() || zen_expression::DateValue::reads(text)),
            PropertyTypeIr::Date => match column.variable(at) {
                Variable::Null => true,
                Variable::String(text) => {
                    text.is_empty() || zen_expression::DateValue::reads(&text)
                }
                other => zen_expression::DateValue::is(&other),
            },
            PropertyTypeIr::Reference { .. } => {
                self.resolved && matches!(column.variable(at), Variable::String(_) | Variable::Null)
            }
        }
    }

    fn objects(&self, target: &str, column: &zen_expression::lane::Column, at: usize) -> bool {
        use zen_expression::lane::Values;
        if !self.schema.entities.contains_key(target) {
            return match (self.schema.dictionaries.get(target), column.variable(at)) {
                (Some(_), Variable::Null) => true,
                (Some(dict), Variable::String(text)) => dict.values().any(|value| **value == *text),
                _ => false,
            };
        }
        match column.values {
            Values::Struct { fields, .. } => self.structs(target, fields, at),
            _ => self.loose(target, &column.variable(at)),
        }
    }

    fn loose_items(&self, prop: &Property, value: &Variable) -> bool {
        let primitive = |item: &Variable| match (&prop.kind, item) {
            (_, Variable::Null) => Some(true),
            (PropertyTypeIr::String, item) => Some(matches!(item, Variable::String(_))),
            (PropertyTypeIr::Number, item) => Some(matches!(item, Variable::Number(_))),
            (PropertyTypeIr::Boolean, item) => Some(matches!(item, Variable::Bool(_))),
            (PropertyTypeIr::Reference { .. }, item) => {
                Some(self.resolved && matches!(item, Variable::String(_)))
            }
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
            if let Some(all) = known {
                return all;
            }
        }
        if matches!(prop.kind, PropertyTypeIr::Reference { .. }) {
            return false;
        }
        let pools = RefIds::default();
        let mut validator = InputValidator {
            entities: &self.schema.entities,
            dictionaries: &self.schema.dictionaries,
            ref_pools: &pools,
            errors: Vec::new(),
            places: smallvec::SmallVec::new(),
            depth: 0,
            path: smallvec::SmallVec::new(),
            dates: Some(&self.dates),
        };
        validator.validate_array_of_property(value, prop);
        validator.errors.is_empty()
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
            let Some(prop) = model.properties.iter().find(|p| *p.name == *key.as_str()) else {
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

    fn loose(&self, target: &str, value: &Variable) -> bool {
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
        match value {
            Variable::Null => return true,
            Variable::Object(_) if nesting(value, 0) <= SHALLOW => {}
            _ => return false,
        }
        if let Some(fits) = self.entity_fits(target, value, 0) {
            return fits;
        }
        let pools = RefIds::default();
        let mut validator = InputValidator {
            entities: &self.schema.entities,
            dictionaries: &self.schema.dictionaries,
            ref_pools: &pools,
            errors: Vec::new(),
            places: smallvec::SmallVec::new(),
            depth: 0,
            path: smallvec::SmallVec::new(),
            dates: Some(&self.dates),
        };
        validator.validate_entity(value, target);
        validator.errors.is_empty()
    }

    fn structs(
        &self,
        target: &str,
        fields: &[(&str, zen_expression::lane::Column)],
        at: usize,
    ) -> bool {
        let Some(model) = self.schema.entities.get(target) else {
            return false;
        };
        fields.iter().all(|(name, column)| {
            match model.properties.iter().find(|p| p.name.as_ref() == *name) {
                None => true,
                Some(prop) => self.property(prop, column, at),
            }
        })
    }

    fn property(&self, prop: &Property, column: &zen_expression::lane::Column, at: usize) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        if !column.valid(at) {
            return true;
        }
        match prop.array {
            false => self.scalar(&prop.kind, column, at),
            true => {
                let Values::List { child, .. } = column.values else {
                    return self.loose_items(prop, &column.variable(at));
                };
                let Some((a, b)) = column.range(at) else {
                    return true;
                };
                let child = match child {
                    Dictionary::Column(child) => *child,
                    other => other.column(),
                };
                (a..b).all(|item| self.scalar(&prop.kind, &child, item))
            }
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

    fn unsure(
        &self,
        kind: &PropertyTypeIr,
        column: &zen_expression::lane::Column,
        len: usize,
    ) -> Option<Vec<bool>> {
        use zen_expression::lane::Values;
        if self.kinded(kind, column) {
            return None;
        }
        match (kind, column.values) {
            (PropertyTypeIr::Relationship { target }, Values::Struct { fields, .. })
                if self.schema.entities.contains_key(target) =>
            {
                let model = self.schema.entities.get(target)?;
                let mut bad: Option<Vec<bool>> = None;
                for (name, field) in fields {
                    if let Some(prop) = model.properties.iter().find(|p| p.name.as_ref() == *name) {
                        Self::merged(&mut bad, self.doubts(prop, field, len));
                    }
                }
                let mut bad = bad?;
                if column.validity.is_some() {
                    bad.iter_mut()
                        .enumerate()
                        .for_each(|(at, bad)| *bad &= column.valid(at));
                }
                Self::kept(bad)
            }
            (PropertyTypeIr::Reference { .. }, _) => {
                Self::kept((0..len).map(|at| !self.scalar(kind, column, at)).collect())
            }
            (_, Values::Dict { keys, values }) => {
                let coded = values.column();
                let mut known: Vec<Option<bool>> = vec![None; coded.len()];
                Self::kept(
                    (0..len)
                        .map(|at| {
                            if !column.valid(at) {
                                return false;
                            }
                            let code = keys.get(at).and_then(|key| usize::try_from(*key).ok());
                            match code.and_then(|code| known.get_mut(code).map(|slot| (code, slot)))
                            {
                                Some((code, slot)) => {
                                    *slot.get_or_insert_with(|| !self.scalar(kind, &coded, code))
                                }
                                None => !self.scalar(kind, column, at),
                            }
                        })
                        .collect(),
                )
            }
            (PropertyTypeIr::Enum(values), _) if Self::string(column) => {
                use zen_expression::lane::ShortKey;
                let known: smallvec::SmallVec<[(u64, &[u8]); 8]> = values
                    .iter()
                    .map(|value| (ShortKey::of(value.as_bytes()), value.as_bytes()))
                    .collect();
                let odd = Self::odd(column, len, |bytes| {
                    let key = ShortKey::of(bytes);
                    known.iter().any(|(head, value)| {
                        *head == key
                            && value.len() == bytes.len()
                            && (bytes.len() <= 8 || *value == bytes)
                    })
                });
                self.refused(kind, column, odd)
            }
            (PropertyTypeIr::Date, _) if Self::string(column) => {
                let tz = zen_expression::context::system_timezone();
                let odd = zen_expression::DateValue::reading(tz, |read| {
                    Self::odd(column, len, |bytes| {
                        bytes.is_empty() || read(bytes).is_some()
                    })
                });
                self.refused(kind, column, odd)
            }
            _ => Self::kept((0..len).map(|at| !self.scalar(kind, column, at)).collect()),
        }
    }

    fn odd(
        column: &zen_expression::lane::Column,
        len: usize,
        mut known: impl FnMut(&[u8]) -> bool,
    ) -> Vec<bool> {
        (0..len)
            .map(|at| column.valid(at) && !column.bytes(at).is_some_and(&mut known))
            .collect()
    }

    fn refused(
        &self,
        kind: &PropertyTypeIr,
        column: &zen_expression::lane::Column,
        mut odd: Vec<bool>,
    ) -> Option<Vec<bool>> {
        for (at, odd) in odd.iter_mut().enumerate().filter(|(_, odd)| **odd) {
            *odd = !self.scalar(kind, column, at);
        }
        Self::kept(odd)
    }

    fn doubts(
        &self,
        prop: &Property,
        column: &zen_expression::lane::Column,
        len: usize,
    ) -> Option<Vec<bool>> {
        use zen_expression::lane::{Dictionary, Values};
        match (prop.array, column.values) {
            (false, _) => self.unsure(&prop.kind, column, len),
            (true, Values::List { child, .. }) => {
                let child = match child {
                    Dictionary::Column(child) => *child,
                    other => other.column(),
                };
                let inner = self.unsure(&prop.kind, &child, child.len())?;
                Self::kept(
                    (0..len)
                        .map(|at| {
                            column.range(at).is_some_and(|(a, b)| {
                                inner.get(a..b).map_or_else(
                                    || (a..b).any(|item| !self.scalar(&prop.kind, &child, item)),
                                    |items| items.contains(&true),
                                )
                            })
                        })
                        .collect(),
                )
            }
            (true, _) => Self::kept(
                (0..len)
                    .map(|at| !self.property(prop, column, at))
                    .collect(),
            ),
        }
    }

    fn typed(&self, prop: &Property, column: &zen_expression::lane::Column) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        match prop.array {
            false => self.kinded(&prop.kind, column),
            true => match column.values {
                Values::List { child, .. } => {
                    let child = match child {
                        Dictionary::Column(child) => *child,
                        other => other.column(),
                    };
                    self.kinded(&prop.kind, &child)
                }
                _ => false,
            },
        }
    }

    fn kinded(&self, kind: &PropertyTypeIr, column: &zen_expression::lane::Column) -> bool {
        use zen_expression::lane::Values;
        match kind {
            PropertyTypeIr::Number => Self::number(column),
            PropertyTypeIr::String => Self::string(column),
            PropertyTypeIr::Boolean => Self::boolean(column),
            PropertyTypeIr::Relationship { target } => {
                match (column.values, self.schema.entities.get(target)) {
                    (Values::Struct { fields, .. }, Some(model)) => {
                        fields.iter().all(|(name, field)| {
                            match model.properties.iter().find(|p| p.name.as_ref() == *name) {
                                None => true,
                                Some(prop) => self.typed(prop, field),
                            }
                        })
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn pool(&self, target: &str, column: &zen_expression::lane::Column, row: usize) -> bool {
        use zen_expression::lane::{Dictionary, Values};
        let Values::List { child, .. } = column.values else {
            return match column.variable(row) {
                Variable::Null => true,
                Variable::Array(items) => items
                    .borrow()
                    .iter()
                    .all(|item| matches!(item, Variable::Null) || self.loose(target, item)),
                _ => false,
            };
        };
        let Some((a, b)) = column.range(row) else {
            return true;
        };
        let child = match child {
            Dictionary::Column(child) => *child,
            other => other.column(),
        };
        (a..b).all(|item| !child.valid(item) || self.objects(target, &child, item))
    }

    fn nesting(column: &zen_expression::lane::Column) -> usize {
        use zen_expression::lane::{Dictionary, Values};
        match &column.values {
            Values::Struct { fields, .. } => {
                1 + fields
                    .iter()
                    .map(|(_, field)| Self::nesting(field))
                    .max()
                    .unwrap_or(0)
            }
            Values::List {
                child: Dictionary::Column(child),
                ..
            } => 1 + Self::nesting(child),
            Values::Dict {
                values: Dictionary::Column(values),
                ..
            } => Self::nesting(values),
            _ => 0,
        }
    }

    fn mark(&mut self, column: &zen_expression::lane::Column, test: impl Fn(&Self, usize) -> bool) {
        for row in 0..self.rows {
            if self.sure[row] && column.valid(row) && !test(self, row) {
                self.sure[row] = false;
            }
        }
    }

    fn path(&mut self, path: &str, column: &zen_expression::lane::Column) -> Option<()> {
        let schema = self.schema;
        let length = path.bytes().filter(|b| *b == b'.').count() + 1;
        let mut segments = path.split('.');
        let first = segments.next()?;
        let rest = length - 1;
        if schema.ref_targets.contains(first) {
            if !self.resolved || rest > 0 {
                return None;
            }
            self.mark(column, |s, row| s.pool(first, column, row));
            return Some(());
        }
        if length + Self::nesting(column) > MAX_RECURSION_DEPTH / 2 {
            self.mark(column, |_, _| false);
            return Some(());
        }
        let global = schema.globals.get(first);
        let start: Option<&str> = match (schema.roots.contains(first), global) {
            (true, _) => Some(first),
            (false, Some(prop)) if rest > 0 => match (&prop.kind, prop.array) {
                (PropertyTypeIr::Relationship { target }, false)
                    if schema.entities.contains_key(target) =>
                {
                    Some(target)
                }
                _ => {
                    self.mark(column, |_, _| false);
                    return Some(());
                }
            },
            (false, _) => None,
        };
        if let Some(mut entity) = start {
            for (depth, segment) in segments.enumerate() {
                let model = schema.entities.get(entity)?;
                let Some(prop) = model.properties.iter().find(|p| p.name.as_ref() == segment)
                else {
                    return Some(());
                };
                if depth + 1 == rest {
                    if let Some(bad) = self.doubts(prop, column, self.rows) {
                        self.sure
                            .iter_mut()
                            .zip(bad)
                            .for_each(|(sure, bad)| *sure &= !bad);
                    }
                    return Some(());
                }
                match (&prop.kind, prop.array) {
                    (PropertyTypeIr::Relationship { target }, false)
                        if schema.entities.contains_key(target) =>
                    {
                        entity = target
                    }
                    _ => {
                        self.mark(column, |_, _| false);
                        return Some(());
                    }
                }
            }
            self.mark(column, |s, row| s.objects(entity, column, row));
            return Some(());
        }
        if let Some(prop) = global {
            match self.typed(prop, column) {
                true => {}
                false => self.mark(column, |s, row| s.property(prop, column, row)),
            }
        }
        Some(())
    }
}

impl InputSchema {
    pub(crate) fn sure(
        &self,
        columns: &zen_expression::lane::Columns,
        converted: bool,
        resolved: bool,
    ) -> Option<Vec<bool>> {
        let dated_global = self.globals.values().any(|p| match &p.kind {
            PropertyTypeIr::Date => true,
            PropertyTypeIr::Relationship { target } => self.dated.contains(target),
            _ => false,
        });
        if (!resolved && !self.ref_targets.is_empty())
            || (!converted && (!self.dated.is_empty() || dated_global))
        {
            return None;
        }
        let mut sureness = Sureness {
            schema: self,
            rows: columns.rows,
            sure: vec![true; columns.rows],
            resolved,
            dates: RefCell::new(HashMap::new()),
        };
        for (path, column) in columns.iter() {
            let before = crate::compiled::census::Census::on()
                .then(|| sureness.sure.iter().filter(|s| !**s).count());
            if sureness.path(path, column).is_none() {
                if crate::compiled::census::Census::on() {
                    crate::compiled::census::Census::record(
                        format!("policy unsure | schema refused | {:?}", column.kind()),
                        columns.rows,
                        0,
                    );
                }
                return None;
            }
            if let Some(before) = before {
                let after = sureness.sure.iter().filter(|s| !**s).count();
                if after > before {
                    crate::compiled::census::Census::record(
                        format!("policy unsure | schema | {path} | {:?}", column.kind()),
                        after - before,
                        0,
                    );
                }
            }
        }
        Some(sureness.sure)
    }
}
