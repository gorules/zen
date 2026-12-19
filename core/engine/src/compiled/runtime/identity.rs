//! Resolve dynamic aliases only on rows reaching a write. The request
//! boundary owns the originals. Descendant frames borrow already isolated
//! receivers, so repeated child invocations see the same handles.
use super::data::contains_handles;
use super::effects::Target;
use super::{Census, Data, Rc, Variable};
use crate::compiled::leaf::Leaf;
use ahash::{HashMap, HashSet};
use std::cell::RefCell;
use zen_types::path::DotPath;

type Handle = *const ();
pub(super) type Handles = HashSet<Handle>;

fn handle(value: &Variable) -> Option<Handle> {
    match value {
        Variable::Object(o) => Some(Rc::as_ptr(o).cast()),
        Variable::Array(a) => Some(Rc::as_ptr(a).cast()),
        _ => None,
    }
}

// Iterative even on very deep input. Repeated occurrences of the same
// receiver in one traversal are visited once.
fn descendants(root: &Variable, found: &mut Handles) {
    let mut stack = vec![root.clone()];
    while let Some(value) = stack.pop() {
        let Some(id) = handle(&value) else { continue };
        if !found.insert(id) {
            continue;
        }
        let container = |v: &&Variable| handle(v).is_some();
        match value {
            Variable::Object(o) => stack.extend(o.borrow().values().filter(container).cloned()),
            Variable::Array(a) => stack.extend(a.borrow().iter().filter(container).cloned()),
            _ => {}
        }
    }
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn locate(value: &Variable, path: &str, tree: bool, found: &mut Handles) {
    if tree && path.is_empty() {
        // A previous exact store may have marked this shell only.
        found.extend(all(value));
        return;
    }
    match value {
        Variable::Array(items) => {
            for item in items.borrow().iter() {
                locate(item, path, tree, found);
            }
        }
        Variable::Object(object) => {
            let (key, tail) = path.split_once('.').unwrap_or((path, ""));
            let object = object.borrow();
            if !tree && tail.is_empty() {
                found.insert(handle(value).unwrap());
            } else if let Some(inner) = object.get_str(&DotPath::unescape(key)) {
                locate(inner, tail, tree, found);
            } else if !tree {
                // A missing parent is created in this existing object.
                found.insert(handle(value).unwrap());
            }
        }
        _ => {}
    }
}

fn all(value: &Variable) -> Handles {
    let mut set = Handles::default();
    descendants(value, &mut set);
    set
}

// A container held outside this request is not an alias in its store.
// Check only other paths in this row. A sole item handle can be observed
// through its containing array, but never through a separate path to it.
pub(super) fn independent(
    list: Option<&Variable>,
    items: &[Variable],
    observed: impl FnOnce(&Handles) -> bool,
) -> bool {
    if items.is_empty() {
        return true;
    }
    let mut targets = Handles::default();
    if let Some(id) = list.and_then(handle) {
        targets.insert(id);
    }
    let mut nested = false;
    for item in items {
        let Variable::Object(object) = item else {
            return false;
        };
        if (list.is_none() || Rc::strong_count(object) > 1)
            && !targets.insert(Rc::as_ptr(object).cast())
        {
            return false;
        }
        let object = object.borrow();
        if object.is_empty() {
            return false;
        }
        for (key, value) in object.iter() {
            if !DotPath::plain(key) {
                return false;
            }
            nested |= handle(value).is_some();
        }
    }
    if nested {
        let mut seen = Handles::default();
        for item in items {
            let Variable::Object(object) = item else {
                unreachable!()
            };
            for child in object.borrow().values().filter(|v| handle(v).is_some()) {
                descendants(child, &mut seen);
            }
        }
        if !seen.is_disjoint(&targets) {
            return false;
        }
    }
    !observed(&targets)
}

pub(super) fn observes(data: &Data<'_>, row: usize, writing: Option<&str>, ids: &Handles) -> bool {
    let mut seen = Handles::default();
    for (key, leaf) in &data.fields {
        if Some(key.as_ref()) == writing || leaf.scalar() {
            continue;
        }
        let Some((base, at)) = leaf.origin(row) else {
            continue;
        };
        if !base.stable_cells() && !contains_handles(base) {
            continue;
        }
        let value = base.get(at);
        if let Some(id) = handle(&value) {
            if ids.contains(&id) {
                return true;
            }
            descendants(&value, &mut seen);
        }
    }
    !seen.is_disjoint(ids)
}

pub(super) struct Candidates<'d, 'a>(Vec<(&'d Leaf<'a>, &'d str, bool)>);

impl<'d, 'a> Candidates<'d, 'a> {
    pub fn new(data: &'d Data<'a>, paths: &'d [Target]) -> Self {
        let mut fields = Vec::new();
        for target in paths {
            for (key, leaf) in &data.fields {
                let path = if key.is_empty() {
                    target.path.as_ref()
                } else if target.tree
                    && (target.path.is_empty() || DotPath::within(key, &target.path))
                {
                    ""
                } else if let Some(tail) = DotPath::tail(&target.path, key) {
                    tail
                } else {
                    continue;
                };
                if contains_handles(leaf) {
                    fields.push((leaf, path, target.tree));
                }
            }
        }
        Self(fields)
    }

    pub fn empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn targets(&self, row: usize) -> Handles {
        let mut result = Handles::default();
        for &(leaf, path, tree) in &self.0 {
            locate(&leaf.get(row), path, tree, &mut result);
        }
        result
    }
}

pub(super) fn handles(data: &Data<'_>, row: usize) -> Handles {
    let mut ids = Handles::default();
    for (_, leaf) in &data.fields {
        if !leaf.scalar() {
            descendants(&leaf.get(row), &mut ids);
        }
    }
    ids
}

// Sharing a fresh result between two calls makes independent objects
// alias one another. Forwarded handles already share identity in the input.
pub(super) fn reusable(input: &Data<'_>, output: &Data<'_>) -> bool {
    !output.fields.iter().any(|(_, leaf)| contains_handles(leaf))
        || (0..output.rows).all(|row| {
            let returned = handles(output, row);
            returned.is_empty() || returned.is_subset(&handles(input, row))
        })
}

// Keep source values alive for as long as their addresses are in use.
// Index only a reached row, never all rows of a sparse selection.
struct Sources<'a> {
    fields: Vec<Leaf<'a>>,
    rows: HashMap<usize, (Vec<Variable>, Handles)>,
}

// Direct activations have a one-to-one row mapping. They can isolate
// their own selected rows and pass the resulting redirects up on return.
// Mapped activations instead share receivers between ordinals, including
// pending and completed waves. Their owner protects the item domain once.
pub(super) struct Boundary<'a> {
    sources: Rc<RefCell<Sources<'a>>>,
    positions: Option<Rc<[usize]>>,
    redirects: Option<Redirects>,
}

pub(super) type Redirects = Rc<RefCell<Vec<Changes>>>;

impl<'a> Boundary<'a> {
    pub fn new(input: &Data<'a>, inherited: Option<&Data<'a>>) -> Option<Self> {
        let fields: Vec<_> = std::iter::once(input)
            .chain(inherited)
            .flat_map(|data| data.fields.iter())
            .filter(|(_, leaf)| contains_handles(leaf))
            .map(|(_, leaf)| leaf.clone())
            .collect();
        (!fields.is_empty()).then(|| Self {
            sources: Rc::new(RefCell::new(Sources {
                fields,
                rows: HashMap::default(),
            })),
            positions: None,
            redirects: None,
        })
    }

    fn source(&self, row: usize) -> usize {
        self.positions.as_ref().map_or(row, |p| p[row])
    }

    pub fn child(&self, at: &[usize], selected: &[usize]) -> (Self, Redirects) {
        let positions = selected.iter().map(|&i| self.source(at[i])).collect();
        let redirects = Redirects::default();
        (
            Self {
                sources: self.sources.clone(),
                positions: Some(positions),
                redirects: Some(redirects.clone()),
            },
            redirects,
        )
    }

    pub fn record(&self, changes: Changes) {
        if let Some(log) = &self.redirects {
            if !changes.rows.is_empty() {
                log.borrow_mut().push(changes);
            }
        }
    }

    // Before return the caller still holds the old names. A private
    // receiver waiting to be redirected must keep its identity until then.
    pub fn pending(&self, row: usize, ids: &Handles) -> bool {
        self.redirects.as_ref().is_some_and(|log| {
            log.borrow().iter().any(|changes| {
                changes.rows.iter().any(|change| {
                    change.original == row
                        && change.known.values().any(|(_, value)| {
                            value
                                .as_ref()
                                .and_then(handle)
                                .is_some_and(|id| ids.contains(&id))
                        })
                })
            })
        })
    }

    pub fn external(&self, row: usize, ids: &mut Handles) {
        let row = self.source(row);
        let mut sources = self.sources.borrow_mut();
        let Sources { fields, rows } = &mut *sources;
        let (_, external) = rows.entry(row).or_insert_with(|| {
            let mut ids = Handles::default();
            let values: Vec<_> = fields.iter().map(|leaf| leaf.get(row)).collect();
            for value in &values {
                descendants(value, &mut ids);
            }
            (values, ids)
        });
        ids.retain(|id| external.contains(id));
    }
}

#[derive(Default)]
pub(super) struct Changes {
    rows: Vec<Row>,
}

struct Row {
    local: usize,
    original: usize,
    wanted: Handles,
    // The same memo serves the working selection, sibling slots and
    // metadata. None means no change. A null sentinel breaks cycles.
    known: HashMap<Handle, (Variable, Option<Variable>)>,
}

impl Row {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn redirect(&mut self, value: &Variable) -> Option<Variable> {
        let id = handle(value)?;
        if let Some((_, result)) = self.known.get(&id) {
            return result.clone();
        }
        self.known.insert(id, (value.clone(), Some(Variable::Null)));
        let direct = self.wanted.contains(&id);
        // Copy the shell only if it is written or a child was redirected.
        // Siblings retain the original handle, including nested lists.
        let result = match value {
            Variable::Object(object) => {
                let object = object.borrow();
                let mut next = direct.then(|| object.clone());
                for (key, child) in object.iter() {
                    if let Some(replacement) = self.redirect(child) {
                        next.get_or_insert_with(|| object.clone())
                            .insert(key.clone(), replacement);
                    }
                }
                next.map(Variable::from_object)
            }
            Variable::Array(items) => {
                let items = items.borrow();
                let mut next = direct.then(|| items.clone());
                for (i, child) in items.iter().enumerate() {
                    if let Some(replacement) = self.redirect(child) {
                        next.get_or_insert_with(|| items.clone())[i] = replacement;
                    }
                }
                next.map(Variable::from_array)
            }
            _ => unreachable!(),
        };
        if result.is_some() {
            Census::domain(
                if direct {
                    "private receiver"
                } else {
                    "alias ancestor"
                },
                1,
                0,
            );
        }
        self.known.get_mut(&id).unwrap().1 = result.clone();
        result
    }
}

impl Changes {
    pub fn add(&mut self, local: usize, original: usize, wanted: Handles) {
        if wanted.is_empty() {
            return;
        }
        self.rows.push(Row {
            local,
            original,
            wanted,
            known: HashMap::default(),
        });
    }

    pub fn ascend(&mut self, at: &[usize], selected: &[usize]) {
        for row in &mut self.rows {
            row.local = selected[row.original];
            row.original = at[row.local];
        }
    }

    pub fn apply(&mut self, data: &mut Data<'_>, local: bool) {
        self.redirect(data, |row| {
            let at = if local { row.local } else { row.original };
            at..at + 1
        });
    }

    pub fn items(&mut self, domain: &mut super::Domain<'_>) {
        self.redirect(&mut domain.items, |row| domain.offsets.range(row.local));
    }

    fn redirect(
        &mut self,
        data: &mut Data<'_>,
        positions: impl Fn(&Row) -> std::ops::Range<usize>,
    ) {
        if self.rows.is_empty() {
            return;
        }
        for (_, leaf) in &mut data.fields {
            if !contains_handles(leaf) {
                continue;
            }
            let mut replacements = Vec::new();
            for row in &mut self.rows {
                for at in positions(row) {
                    if let Some(value) = row.redirect(&leaf.get(at)) {
                        replacements.push((at, value));
                    }
                }
            }
            if replacements.is_empty() {
                continue;
            }
            Census::domain("alias cells", replacements.len(), size_of::<Variable>());
            // Only a present container can be redirected. A sparse overlay
            // inherits all other payloads and presence bits from its source.
            let dense = replacements.len() == data.rows
                && replacements.iter().enumerate().all(|(i, (at, _))| i == *at);
            if dense {
                *leaf = Leaf::Any(replacements.into_iter().map(|(_, v)| v).collect());
            } else {
                let mut loc: Vec<_> = (0..data.rows).map(|i| (0, i)).collect();
                let values = replacements
                    .into_iter()
                    .enumerate()
                    .map(|(i, (row, v))| {
                        loc[row] = (1, i);
                        v
                    })
                    .collect();
                *leaf = Leaf::stitched(vec![leaf.clone(), Leaf::Any(values)], loc.into());
            }
        }
    }
}
