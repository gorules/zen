use crate::compiled::core::list::Frame;
use crate::compiled::leaf::{Bits, ColumnBuilder, Leaf, Records};
use crate::compiled::policy::artifact::Artifact as EvalArtifact;
use crate::compiled::shred::{Normalizer, Shred};
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::lane::{Column, Columns, Dictionary, Program, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;
use zen_types::variable::VariableMap;

pub(super) struct Field<'a> {
    pub name: Arc<str>,
    pub leaf: Leaf<'a>,
    pub present: Option<Rc<[u64]>>,
    pub input: bool,
}

pub(super) struct Entity<'a> {
    pub name: Arc<str>,
    pub path: Arc<str>,
    pub owner: Option<Arc<str>>,
    pub entry: usize,
    pub frame: Frame,
    pub fields: Vec<Field<'a>>,
    pub active: bool,
    pub hosted: Option<Rc<[usize]>>,
    pub link: Option<(usize, Rc<[usize]>)>,
    pub items: Option<Rc<[u64]>>,
    pub single: Option<Rc<[u64]>>,
    cache: Option<Vec<Variable>>,
}

impl<'a> Entity<'a> {
    pub fn sure(
        artifact: &EvalArtifact,
        columns: &Columns,
        entities: &[Entity],
        goals: &[Arc<str>],
        converted: bool,
        resolved: bool,
        validated: bool,
    ) -> Option<smallvec::SmallVec<[bool; 16]>> {
        let shredded: Vec<&Entity> = entities
            .iter()
            .filter(|entity| entity.hosted.is_some())
            .collect();
        if shredded.is_empty() {
            return artifact.sure(columns, goals, converted, resolved, validated);
        }
        let names: Vec<Vec<std::borrow::Cow<str>>> = shredded
            .iter()
            .map(|entity| {
                entity
                    .fields
                    .iter()
                    .map(|field| DotPath::unescape(&field.name))
                    .collect()
            })
            .collect();
        let parts: Vec<Vec<(&str, Column)>> = shredded
            .iter()
            .zip(&names)
            .map(|(entity, names)| {
                entity
                    .fields
                    .iter()
                    .zip(names)
                    .map(|(field, name)| match &field.leaf {
                        Leaf::Dated(dated) if !dated.settled() => {
                            (name.as_ref(), dated.raw().column())
                        }
                        leaf => (name.as_ref(), leaf.column()),
                    })
                    .collect()
            })
            .collect();
        let items: Vec<Column> = parts
            .iter()
            .zip(&shredded)
            .map(|(fields, entity)| Column {
                values: Values::Struct {
                    fields,
                    len: entity.frame.children,
                },
                validity: entity.items(),
            })
            .collect();
        let lists: Vec<(usize, Column)> = items
            .iter()
            .zip(&shredded)
            .map(|(item, entity)| {
                (
                    entity.entry,
                    Column {
                        values: Values::List {
                            offsets: &entity.frame.offsets,
                            child: Dictionary::Column(item),
                        },
                        validity: entity.frame.validity.as_deref().map(|bits| (bits, 0)),
                    },
                )
            })
            .collect();
        let mut replaced = Columns::new(columns.rows);
        for (index, (path, column)) in columns.iter().enumerate() {
            let column = lists
                .iter()
                .find(|(entry, _)| *entry == index)
                .map_or(*column, |(_, list)| *list);
            replaced = replaced.column(path, column);
        }
        artifact.sure(&replaced, goals, converted, resolved, validated)
    }

    pub fn new(
        name: Arc<str>,
        path: Arc<str>,
        owner: Option<Arc<str>>,
        entry: usize,
        list: Column<'a>,
    ) -> Option<Self> {
        let Values::List {
            offsets,
            child: Dictionary::Column(child),
        } = list.values
        else {
            return None;
        };
        let Values::Struct { fields, len } = child.values else {
            return None;
        };
        let items = Bits::validity(child.validity, len).map(Rc::from);
        let fields = fields
            .iter()
            .map(|(name, column)| Field {
                name: Arc::from(DotPath::escape(name).as_ref()),
                leaf: Normalizer::lean(*column, len),
                present: None,
                input: true,
            })
            .collect();
        let rows = offsets.len().saturating_sub(1);
        let validity = Bits::partial(list.validity, rows);
        Some(Self {
            name,
            path,
            owner,
            entry,
            frame: Frame {
                offsets: Rc::from(offsets),
                validity: validity.map(|(bits, offset)| Rc::from(Bits::window(bits, offset, rows))),
                children: len,
            },
            fields,
            active: true,
            hosted: None,
            link: None,
            items,
            single: None,
            cache: None,
        })
    }

    pub fn linked(
        path: Arc<str>,
        entry: usize,
        frame: Frame,
        fields: Vec<Field<'a>>,
        link: Option<(usize, Rc<[usize]>)>,
        items: Option<Rc<[u64]>>,
    ) -> Self {
        Self {
            name: Arc::from(""),
            path,
            owner: None,
            entry,
            frame,
            fields,
            active: true,
            hosted: None,
            link,
            items,
            single: None,
            cache: None,
        }
    }

    pub fn items(&self) -> Option<(&[u64], usize)> {
        self.items.as_deref().map(|bits| (bits, 0))
    }

    pub fn void(&self, child: usize) -> bool {
        self.items
            .as_ref()
            .is_some_and(|items| !Bits::get(items, child))
    }

    pub fn gathered(&self, index: &Rc<[usize]>) -> Vec<Field<'a>> {
        if self.frame.children == 0 {
            return Vec::new();
        }
        self.fields
            .iter()
            .map(|field| Field {
                name: field.name.clone(),
                leaf: field.leaf.pick(index),
                present: field
                    .present
                    .as_ref()
                    .map(|bits| Rc::from(Bits::gather(bits, index))),
                input: field.input,
            })
            .collect()
    }

    pub fn relinked(&mut self, fields: Vec<Field<'a>>) {
        self.fields = fields;
        self.cache = None;
    }

    pub fn shredded(
        name: Arc<str>,
        path: Arc<str>,
        owner: Option<Arc<str>>,
        entry: usize,
        shred: Shred,
    ) -> Self {
        let fields = shred
            .fields
            .into_iter()
            .map(|(name, array)| Field {
                name,
                leaf: Leaf::typed(array),
                present: None,
                input: true,
            })
            .collect();
        Self {
            name,
            path,
            owner,
            entry,
            frame: shred.frame,
            fields,
            active: true,
            hosted: Some(shred.hosted),
            link: None,
            items: shred.items,
            single: None,
            cache: None,
        }
    }

    pub fn listed(path: Arc<str>, entry: usize, records: &Records<'a>) -> Self {
        let children = records.count();
        Self {
            name: path.clone(),
            path,
            owner: None,
            entry,
            frame: Frame {
                offsets: records.offsets().into(),
                validity: Some(records.validity().into()),
                children,
            },
            fields: records
                .fields()
                .iter()
                .map(|(key, leaf, present)| Field {
                    name: Arc::from(key.as_str()),
                    leaf: leaf.clone(),
                    present: Some(present.clone()),
                    input: false,
                })
                .collect(),
            active: true,
            hosted: None,
            link: None,
            items: records.items(),
            single: None,
            cache: None,
        }
    }

    pub fn domain<'p>(
        &'p self,
        fields: &'p [(Arc<str>, Leaf<'a>)],
    ) -> crate::compiled::vm::Domain<'p> {
        crate::compiled::vm::Domain {
            children: self.frame.children,
            offsets: &self.frame.offsets,
            present: self.frame.validity.as_deref().map(|m| (m, 0)),
            items: self.items(),
            fields: fields
                .iter()
                .map(|(name, leaf)| (name.as_ref(), leaf.lane_column()))
                .collect(),
        }
    }

    pub fn read(&self, program: &Program) -> Vec<(Arc<str>, Leaf<'a>)> {
        let read = program
            .source_items(&self.path)
            .filter(|items| !items.escapes);
        self.fields
            .iter()
            .enumerate()
            .filter(|(_, field)| {
                read.as_ref()
                    .is_none_or(|items| items.fields.contains(&field.name))
            })
            .map(|(at, field)| {
                let dated = || read.is_some() && program.dated_field(&field.name);
                (field.name.clone(), self.view(at).instants(None, dated))
            })
            .collect()
    }

    pub fn field(&self, name: &str) -> Option<usize> {
        self.fields.iter().rposition(|f| f.name.as_ref() == name)
    }

    pub fn flat(&self) -> bool {
        self.fields.iter().all(|f| DotPath::plain(&f.name))
    }

    pub fn overlaps(&self, name: &str) -> bool {
        self.fields.iter().any(|f| DotPath::nested(&f.name, name))
    }

    pub fn holds(&self, field: usize, child: usize) -> bool {
        Self::present(&self.fields[field], child)
    }

    fn present(field: &Field, child: usize) -> bool {
        match field.input {
            true => field.leaf.valid_at(child) || !matches!(field.leaf.get(child), Variable::Null),
            false => field
                .present
                .as_ref()
                .is_none_or(|bits| Bits::get(bits, child)),
        }
    }

    fn held(field: &Field, children: usize) -> Vec<u64> {
        let mut bits = field.leaf.validity(children);
        Bits::trim(&mut bits, children);
        let full = bits.iter().map(|w| w.count_ones() as usize).sum::<usize>() == children;
        if !full {
            for child in 0..children {
                if !Bits::get(&bits, child) && !matches!(field.leaf.get(child), Variable::Null) {
                    Bits::set(&mut bits, child, true);
                }
            }
        }
        bits
    }

    pub fn view(&self, field: usize) -> Leaf<'a> {
        let field = &self.fields[field];
        match &field.present {
            Some(bits) => Leaf::masked(field.leaf.clone(), bits),
            None => field.leaf.clone(),
        }
    }

    fn object(&self, child: usize) -> Variable {
        if self.void(child) {
            return Variable::Null;
        }
        let present = self
            .fields
            .iter()
            .filter(|field| Self::present(field, child))
            .map(|field| {
                let value = match field.leaf.get(child) {
                    value @ (Variable::Object(_) | Variable::Array(_)) => {
                        value.depth_clone(usize::MAX)
                    }
                    other => other,
                };
                (field, value)
            });
        if !self.flat() {
            let object = Variable::empty_object();
            for (field, value) in present {
                object.escaped_insert(&field.name, value);
            }
            return object;
        }
        let mut map = VariableMap::with_capacity(self.fields.len());
        for (field, value) in present {
            map.insert(Symbol::from(field.name.as_ref()), value);
        }
        Variable::from_object(map)
    }

    pub fn item(&self, child: usize) -> Variable {
        match &self.cache {
            Some(cache) => cache[child].shallow_clone(),
            None => self.object(child),
        }
    }

    pub fn materialize(&mut self) {
        if self.cache.is_none() {
            self.cache = Some(
                (0..self.frame.children)
                    .map(|child| self.object(child))
                    .collect(),
            );
        }
    }

    pub fn cached(&self) -> bool {
        self.cache.is_some()
    }

    pub fn objects(&self) -> &[Variable] {
        self.cache.as_deref().unwrap_or_default()
    }

    pub fn records(&self, rows: usize) -> Leaf<'a> {
        let offsets: Vec<i32> = self
            .frame
            .offsets
            .get(..=rows)
            .map_or_else(Vec::new, <[i32]>::to_vec);
        let valid = match &self.frame.validity {
            Some(bits) => Bits::window(bits, 0, rows),
            None => Bits::ones(rows),
        };
        let layered = self.layered();
        let fields = layered
            .as_deref()
            .unwrap_or(&self.fields)
            .iter()
            .map(|field| {
                let present: Rc<[u64]> = match (&field.present, field.input) {
                    (Some(bits), _) => bits.clone(),
                    (None, false) => Bits::ones(self.frame.children).into(),
                    (None, true) => Self::held(field, self.frame.children).into(),
                };
                (
                    Symbol::from(field.name.as_ref()),
                    field.leaf.clone(),
                    present,
                )
            })
            .collect();
        let nulled = self.items.as_ref().map(|items| {
            let mut nulled: Vec<u64> = items.iter().map(|word| !word).collect();
            Bits::trim(&mut nulled, self.frame.children);
            Rc::from(nulled)
        });
        Leaf::Records(Rc::new(crate::compiled::leaf::Records::new(
            rows, offsets, valid, fields, nulled,
        )))
    }

    fn layered(&self) -> Option<Vec<Field<'a>>> {
        let under = |field: &Field| {
            self.fields
                .iter()
                .any(|other| DotPath::under(&field.name, &other.name))
        };
        if !self.fields.iter().any(under) {
            return None;
        }
        let children = self.frame.children;
        let layered = self
            .fields
            .iter()
            .filter(|field| !under(field))
            .map(|root| {
                let group: Vec<&Field> = self
                    .fields
                    .iter()
                    .filter(|field| DotPath::within(&field.name, &root.name))
                    .collect();
                let mut present = vec![0u64; children.div_ceil(64)];
                let values: Rc<[Variable]> = (0..children)
                    .map(|child| {
                        let object = Variable::empty_object();
                        for field in group.iter().filter(|field| Self::present(field, child)) {
                            object.escaped_insert(
                                &field.name,
                                field.leaf.get(child).depth_clone(usize::MAX),
                            );
                        }
                        let reached =
                            root.name
                                .split('.')
                                .try_fold(object, |value, segment| match value {
                                    Variable::Object(map) => map
                                        .borrow()
                                        .get_str(&DotPath::unescape(segment))
                                        .map(Variable::shallow_clone),
                                    _ => None,
                                });
                        match reached {
                            Some(value) => {
                                Bits::set(&mut present, child, true);
                                value
                            }
                            None => Variable::Null,
                        }
                    })
                    .collect();
                Field {
                    name: root.name.clone(),
                    leaf: Leaf::Any(values),
                    present: Some(present.into()),
                    input: false,
                }
            });
        Some(layered.collect())
    }

    pub fn compose(&self, row: usize) -> Option<Variable> {
        let (a, b) = self.frame.range(row)?;
        if b == a + 1
            && self
                .single
                .as_ref()
                .is_some_and(|single| Bits::get(single, row))
        {
            return Some(self.item(a));
        }
        Some(Variable::from_array(match &self.cache {
            Some(cache) => cache[a..b].iter().map(Variable::shallow_clone).collect(),
            None => (a..b).map(|child| self.object(child)).collect(),
        }))
    }

    pub fn write(&mut self, name: Arc<str>, leaf: Leaf<'a>, kids: &Rc<[usize]>) {
        if let Some(cache) = &self.cache {
            let key = Symbol::from(name.as_ref());
            for (local, &child) in kids.iter().enumerate() {
                match (cache.get(child), DotPath::plain(&name)) {
                    (Some(object), false) => {
                        object.escaped_insert(&name, leaf.get(local));
                    }
                    (Some(Variable::Object(map)), true) => {
                        map.borrow_mut().insert(key.clone(), leaf.get(local));
                    }
                    _ => {}
                }
            }
        }
        let total = self.frame.children;
        let full = kids.len() == total;
        let (leaf, present) = match full {
            true => (leaf, self.items.clone()),
            false => {
                let mut bits = vec![0u64; total.div_ceil(64)];
                kids.iter()
                    .filter(|&&child| !self.void(child))
                    .for_each(|&child| Bits::set(&mut bits, child, true));
                (
                    Leaf::scattered(leaf, kids.clone(), total),
                    Some(Rc::from(bits)),
                )
            }
        };
        let fresh = Field {
            name,
            leaf,
            present,
            input: false,
        };
        match (self.field(&fresh.name), full) {
            (None, _) => self.fields.push(fresh),
            (Some(at), true) => self.fields[at] = fresh,
            (Some(at), false) => {
                let old = &self.fields[at];
                let (new_column, old_column) = (fresh.leaf.column(), old.leaf.column());
                let mut builder = ColumnBuilder::with_capacity(total);
                let mut bits = vec![0u64; total.div_ceil(64)];
                for child in 0..total {
                    match (Self::present(&fresh, child), Self::present(old, child)) {
                        (true, _) => {
                            builder.push_cell(&new_column, child);
                            Bits::set(&mut bits, child, true);
                        }
                        (false, true) => {
                            builder.push_cell(&old_column, child);
                            Bits::set(&mut bits, child, true);
                        }
                        (false, false) => builder.push_null(),
                    }
                }
                let merged = Field {
                    name: fresh.name.clone(),
                    leaf: Leaf::typed(builder.finish()),
                    present: Some(bits.into()),
                    input: false,
                };
                self.fields[at] = merged;
            }
        }
    }
}
