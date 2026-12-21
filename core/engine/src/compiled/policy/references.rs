//! Validation binds ordinary reference fields and pool ID columns on
//! the same guarded layout as the VM inputs. The lookup directory is
//! local to one request. Only its ordinal selections survive admission.
use super::artifact::Artifact;
use super::requirements::{Requirements, Suffix};
use super::Key;
use crate::compiled::census::Census;
use crate::compiled::leaf::{Bits, Leaf};
use crate::compiled::runtime::references::{Binding, Ordinal, Picks};
use crate::compiled::runtime::{references, shared_receivers, Data, Program, RawLayout};
use crate::policy::ir::{Property, PropertyTypeIr};
use ahash::HashMap;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;
use zen_types::path::DotPath;

pub(super) struct Plan {
    pools: Vec<Pool>,
    schedule: references::Schedule,
}

struct Pool {
    key: Key,
    fields: Vec<Link>,
    execution: references::Plan,
    converted_id: bool,
}

struct Link {
    path: Key,
    array: bool,
    required: Vec<Suffix>,
}

#[derive(Clone, Copy)]
struct Field(usize);

impl Field {
    fn bind(raw: &RawLayout<'_>, data: &Data<'_>, name: &str) -> Option<Option<Self>> {
        // A layered receiver may contain several reference paths. The
        // winner and any opaque ancestor then belong to the row validator.
        let slot = data.fields.first_slot(name);
        raw.direct(name, slot.is_some()).then(|| slot.map(Self))
    }
}

pub(super) struct Bound(Vec<Positions>);

struct Positions {
    target: Key,
    pool: Option<Field>,
    id: Option<usize>,
    paths: Vec<Path>,
    shells: bool,
}

struct Path {
    key: Key,
    array: bool,
    slot: Field,
    link: usize,
    members: Vec<Box<[usize]>>,
}

fn column<'a>(data: &Data<'a>, Field(slot): Field) -> Option<Column<'a>> {
    // A foreign scalar may replace a text or Any column without
    // changing the name guard. Inspect the current descriptor.
    match &data.fields.get(slot)?.1 {
        Leaf::Input(input) => Some(input.column),
        _ => None,
    }
}

impl Plan {
    pub(super) fn link(artifact: &Artifact, inputs: &Requirements, program: &Program) -> Self {
        let pools: Vec<_> = artifact
            .targets
            .iter()
            .map(|target| {
                let fields: Vec<_> = artifact
                    .reference_fields
                    .iter()
                    .filter(|f| &f.target == target)
                    .map(|f| Link {
                        path: f.path.clone(),
                        array: f.array,
                        required: if f.array {
                            Vec::new()
                        } else {
                            inputs.suffixes(&f.path)
                        },
                    })
                    .collect();
                let keys: Vec<_> = fields.iter().map(|f| (f.path.clone(), f.array)).collect();
                Pool {
                    key: target.clone(),
                    fields,
                    execution: references::Plan::link(program, target, &keys),
                    converted_id: artifact.input_schema.date_property(&format!("{target}.id")),
                }
            })
            .collect();
        let schedule = references::Schedule::link(pools.iter().map(|p| &p.execution));
        Self { pools, schedule }
    }

    pub(super) fn bind(&self, raw: &RawLayout<'_>, data: &Data<'_>) -> Option<Bound> {
        let mut pools = Vec::with_capacity(self.pools.len());
        let mut seen = ahash::HashSet::default();
        for target in &self.pools {
            // IDs in the row directory are read after declared date conversion.
            if target.converted_id || !DotPath::plain(&target.key) {
                return None;
            }
            let pool = Field::bind(raw, data, &target.key)?;
            let id = if let Some(Field(slot)) = pool {
                let column = column(data, Field(slot))?;
                if let Some(child) = column.items() {
                    let Values::Struct { fields, .. } = child.values else {
                        // Lists of dynamic item handles use the same ID
                        // lookup as flat arrays, with a native span.
                        if !matches!(child.values, Values::Any(_)) {
                            return None;
                        }
                        pools.push(self.positions(target, pool, None, raw, data, &mut seen)?);
                        continue;
                    };
                    let mut names = ahash::HashSet::default();
                    if fields.iter().any(|(key, _)| !names.insert(*key)) {
                        return None;
                    }
                    fields.iter().position(|(name, _)| *name == "id")
                } else {
                    None
                }
            } else {
                None
            };
            pools.push(self.positions(target, pool, id, raw, data, &mut seen)?);
        }
        if !pools.is_empty() {
            Census::domain("reference pool layouts bound", pools.len(), 0);
        }
        Some(Bound(pools))
    }

    fn positions(
        &self,
        target: &Pool,
        pool: Option<Field>,
        id: Option<usize>,
        raw: &RawLayout<'_>,
        data: &Data<'_>,
        seen: &mut ahash::HashSet<Key>,
    ) -> Option<Positions> {
        let mut paths = Vec::new();
        for (index, link) in target.fields.iter().enumerate() {
            if !link.path.split('.').all(DotPath::plain)
                || self
                    .pools
                    .iter()
                    .any(|p| DotPath::overlaps(&link.path, &p.key))
                || !seen.insert(link.path.clone())
            {
                return None;
            }
            let Some(field) = Field::bind(raw, data, &link.path)? else {
                continue;
            };
            column(data, field)?;
            let members = match pool.and_then(|p| column(data, p)?.items()) {
                Some(items) => link
                    .required
                    .iter()
                    .map(|p| p.bind(items))
                    .collect::<Option<Vec<_>>>()?,
                None => Vec::new(),
            };
            paths.push(Path {
                key: link.path.clone(),
                array: link.array,
                slot: field,
                link: index,
                members,
            });
        }
        // An escaping nested native object would otherwise be synthesized
        // separately by the projection and the returned pool. Dynamic
        // children already carry real handles and can be gathered as-is.
        let shells = pool
            .and_then(|p| column(data, p)?.items())
            .is_some_and(|item| {
                let Values::Struct { fields, .. } = item.values else {
                    return false;
                };
                fields.iter().any(|(_, field)| {
                    let mut value = *field;
                    while let Values::Dict { values, .. } = value.values {
                        value = values.column();
                    }
                    matches!(value.values, Values::List { .. } | Values::Struct { .. })
                })
            });
        Some(Positions {
            target: target.key.clone(),
            pool,
            id,
            paths,
            shells,
        })
    }
}

// Borrow native text buffers. Retain a dynamic ID symbol only across
// the short borrow of its enclosing object.
enum Name<'a> {
    Text(&'a str),
    Shared(zen_types::symbol::Symbol),
}

impl AsRef<str> for Name<'_> {
    fn as_ref(&self) -> &str {
        match self {
            Self::Text(id) => id,
            Self::Shared(id) => id,
        }
    }
}

// Column::text deliberately excludes dynamic text. Pool identity uses
// the same text conversion as the ordinary row directory, even for a
// later duplicate ID stored inside a dictionary.
fn text<'a>(mut column: Column<'a>, mut row: usize) -> Option<&'a str> {
    loop {
        if !column.valid(row) {
            return None;
        }
        match column.values {
            Values::Any(values) => return values.get(row)?.as_str(),
            Values::Dict { values, .. } => {
                row = column.code(row)?;
                column = values.column();
            }
            _ => return column.text(row),
        }
    }
}

enum Source<'a> {
    Cells(&'a [Variable]),
    Native(Column<'a>, usize, usize, Option<usize>),
}

impl<'a> Source<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Cells(items) => items.len(),
            Self::Native(_, start, end, _) => end - start,
        }
    }

    fn id(&self, at: usize) -> Option<Name<'a>> {
        let item = match self {
            Self::Cells(items) => items.get(at)?,
            Self::Native(items, start, _, slot) => {
                let i = start + at;
                if !items.valid(i) {
                    return None;
                }
                match items.values {
                    Values::Struct { fields, .. } => {
                        let ids = fields[(*slot)?].1;
                        return text(ids, i).map(Name::Text);
                    }
                    Values::Any(values) => values.get(i)?,
                    _ => return None,
                }
            }
        };
        let Variable::Object(object) = item else {
            return None;
        };
        let fields = object.borrow();
        let id = fields.get_str("id")?;
        Some(Name::Shared(match id {
            Variable::String(symbol) => symbol.clone(),
            other => other.as_str()?.into(),
        }))
    }

    fn required(&self, slot: Ordinal, required: &[Suffix], bound: &Path) -> bool {
        match self {
            Self::Cells(items) => required.iter().all(|probe| !probe.missing(&items[slot.0])),
            Self::Native(column, start, _, _) => required.iter().enumerate().all(|(i, probe)| {
                Census::domain("reference requirement paths probed", 1, 0);
                !probe.native(*column, start + slot.0, &bound.members[i])
            }),
        }
    }
}

// The row evaluator collects a map in encounter order. Duplicate IDs
// select the last item, independently of repeated picks or pool order.
struct Index<'a> {
    ids: smallvec::SmallVec<[(Name<'a>, Ordinal); 8]>,
}

impl<'a> Index<'a> {
    fn new(source: &Source<'a>) -> Self {
        let ids = (0..source.len())
            .filter_map(|i| Some((source.id(i)?, Ordinal(i))))
            .collect();
        Self { ids }
    }
}

fn span<'a>(
    source: Option<Column<'a>>,
    row: usize,
    id: Option<usize>,
    use_items: impl FnOnce(Source<'_>) -> bool,
) -> bool {
    let Some(source) = source.filter(|c| c.valid(row)) else {
        return use_items(Source::Cells(&[]));
    };
    match source.values {
        Values::Any(items) => match items.get(row) {
            Some(Variable::Array(items)) => use_items(Source::Cells(&items.borrow())),
            Some(Variable::Null) | None => use_items(Source::Cells(&[])),
            _ => false,
        },
        _ => match source.list_range(row) {
            Some((a, b)) => use_items(Source::Native(source.items().unwrap(), a, b, id)),
            None if source.null(row) => use_items(Source::Cells(&[])),
            None => false,
        },
    }
}

fn ids(
    source: Column<'_>,
    row: usize,
    array: bool,
    mut pick: impl FnMut(Option<&str>) -> bool,
) -> bool {
    if !source.valid(row) || source.null(row) {
        return true;
    }
    if !array {
        return text(source, row).is_some_and(|id| pick(Some(id)));
    }
    if let Values::Any(values) = source.values {
        let Some(Variable::Array(items)) = values.get(row) else {
            return false;
        };
        return items.borrow().iter().all(|item| match item {
            Variable::String(id) => pick(Some(id.as_str())),
            Variable::Null => pick(None),
            _ => false,
        });
    }
    let Some((start, end)) = source.list_range(row) else {
        return false;
    };
    let items = source.items().unwrap();
    (start..end).all(|i| {
        if items.null(i) {
            pick(None)
        } else {
            text(items, i).is_some_and(|id| pick(Some(id)))
        }
    })
}

pub(super) struct Selected(Vec<Option<(Vec<Picks>, bool)>>);

impl Bound {
    pub(super) fn covers(&self, parent: Option<&Key>, name: &str, prop: &Property) -> bool {
        let PropertyTypeIr::Reference { target } = &prop.kind else {
            return false;
        };
        self.0.iter().any(|p| {
            &p.target == target
                && p.paths.iter().any(|path| {
                    path.array == prop.array
                        && match parent {
                            Some(parent) => DotPath::tail(&path.key, parent) == Some(name),
                            None => path.key.as_ref() == name,
                        }
                })
        })
    }

    pub(super) fn select(
        &self,
        plan: &Plan,
        data: &Data<'_>,
        sure: &mut [bool],
        pools: super::validator::FlatPools<'_>,
    ) -> Option<Selected> {
        // An absent field is a structural fact. If a previously bound
        // leaf is no longer directly readable, its Linked schema check
        // must never be discharged as though the field were absent.
        let read = |slot: Field, key: &Key| {
            if &data.fields.get(slot.0)?.0 != key {
                return None;
            }
            column(data, slot)
        };
        let mut selected = Vec::new();
        let mut flat = smallvec::SmallVec::<[u64; 2]>::new();
        for (bound, pool) in self.0.iter().zip(&plan.pools) {
            let source = match bound.pool {
                Some(slot) => {
                    // Raw schema slots and executable fields can differ.
                    // Bind only the exact backing validated on this call.
                    let column = read(slot, &bound.target)?;
                    if pools.covers(column) {
                        if slot.0 / 64 >= flat.len() {
                            flat.resize(slot.0 / 64 + 1, 0);
                        }
                        Bits::on(&mut flat, slot.0);
                    }
                    Some(column)
                }
                None => None,
            };
            if bound.paths.is_empty() {
                selected.push(None);
                continue;
            }
            let reads: Vec<_> = bound
                .paths
                .iter()
                .map(|path| Some((path, &pool.fields[path.link], read(path.slot, &path.key)?)))
                .collect::<Option<_>>()?;
            let mut paths: Vec<_> = bound
                .paths
                .iter()
                .map(|p| Picks::new(p.key.clone(), p.array, data.rows))
                .collect();
            let mut scanned = 0;
            let mut positions = 0;
            for (row, keep) in sure.iter_mut().enumerate() {
                if *keep {
                    *keep = span(source, row, bound.id, |items| {
                        scanned += items.len();
                        let index = Index::new(&items);
                        // Bound the inline search. Wider pools build one
                        // directory for all picks and sibling references.
                        let lookup: Option<HashMap<&str, Ordinal>> =
                            (index.ids.len() > 8).then(|| {
                                index
                                    .ids
                                    .iter()
                                    .map(|(id, at)| (id.as_ref(), *at))
                                    .collect()
                            });
                        paths
                            .iter_mut()
                            .zip(&reads)
                            .all(|(path, (position, field, read))| {
                                ids(*read, row, field.array, |id| {
                                    positions += 1;
                                    let Some(id) = id else {
                                        path.push(None);
                                        return true;
                                    };
                                    let found = match &lookup {
                                        Some(index) => index.get(id).copied(),
                                        None => index.ids.iter().rev().find_map(|(key, at)| {
                                            (key.as_ref() == id).then_some(*at)
                                        }),
                                    };
                                    let Some(slot) = found else { return false };
                                    path.push(Some(slot));
                                    items.required(slot, &field.required, position)
                                })
                            })
                    });
                }
                for path in &mut paths {
                    path.commit(*keep);
                }
            }
            Census::domain("reference pool items indexed", scanned, 0);
            Census::domain("reference positions probed", positions, 0);
            selected.push(Some((paths, bound.shells)));
        }
        // A native list span has no stored outer shell. Group all
        // dynamically stored ID lists across pools for one sibling
        // search per request, after schema and membership checks.
        let mut lists = smallvec::SmallVec::<[_; 2]>::new();
        for (bound, selection) in self.0.iter().zip(&selected) {
            let Some((paths, _)) = selection else {
                continue;
            };
            for (field, picks) in bound.paths.iter().zip(paths) {
                if field.array {
                    if let Values::Any(values) = column(data, field.slot)?.values {
                        lists.push((field.slot.0, values, picks));
                    }
                }
            }
        }
        if !lists.is_empty() {
            for (row, keep) in sure.iter_mut().enumerate() {
                if !*keep {
                    continue;
                }
                let receivers = lists.iter().filter_map(|(slot, values, picks)| {
                    picks.matched(row).then(|| (*slot, &values[row]))
                });
                if shared_receivers(data, row, receivers, &flat) {
                    Census::domain("reference shared ID lists", 1, 0);
                    *keep = false;
                }
            }
        }
        drop(lists);
        Some(Selected(selected))
    }
}

impl Selected {
    pub(super) fn bind(
        self,
        plan: &Plan,
        live: &Rc<[usize]>,
        sure: Option<&[bool]>,
        data: &mut Data<'_>,
    ) -> Option<references::Bindings> {
        if self.0.is_empty() {
            return None;
        }
        let pools: Vec<_> = plan
            .pools
            .iter()
            .zip(self.0)
            .map(|(pool, selection)| {
                let (paths, shells) = selection?;
                Binding::prepare(
                    (!shells).then_some(&pool.execution),
                    &pool.key,
                    paths,
                    live,
                    sure,
                    data,
                )
            })
            .collect();
        pools
            .iter()
            .any(Option::is_some)
            .then(|| plan.schedule.bind(pools))
    }
}
