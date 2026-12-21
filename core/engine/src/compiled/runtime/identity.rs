//! Resolve dynamic aliases only on rows reaching a write. The request
//! boundary owns the originals. Descendant frames borrow already isolated
//! receivers, so repeated child invocations see the same handles.
use super::data::{contains_handles, Scatter};
use super::effects::Target;
use super::{Census, Data, Rc, Variable};
use crate::compiled::leaf::{Bits, Leaf, OccurrencePath};
use ahash::{HashMap, HashSet};
use std::cell::{OnceCell, RefCell};
use zen_expression::lane::{Column, Dictionary, Values};
use zen_types::path::DotPath;

type Handle = *const ();
pub(super) type Handles = HashSet<Handle>;

// A projected activation can hide a live alias. Query the caller without
// widening the argument or copying its slots.
pub(super) type Observer<'s> = &'s dyn Fn(usize, &str, &Handles) -> bool;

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
    walk(root, found, |_, _| false);
}

fn walk(
    root: &Variable,
    found: &mut Handles,
    mut matches: impl FnMut(&Variable, Handle) -> bool,
) -> bool {
    let mut stack = smallvec::SmallVec::<[Variable; 2]>::new();
    stack.push(root.clone());
    while let Some(value) = stack.pop() {
        let Some(id) = handle(&value) else { continue };
        if !found.insert(id) {
            continue;
        }
        if matches(&value, id) {
            return true;
        }
        let container = |v: &&Variable| handle(v).is_some();
        match value {
            Variable::Object(o) => stack.extend(o.borrow().values().filter(container).cloned()),
            Variable::Array(a) => stack.extend(a.borrow().iter().filter(container).cloned()),
            _ => {}
        }
    }
    false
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

fn nested_handles<'a>(items: impl IntoIterator<Item = &'a Variable>, seen: &mut Handles) {
    for item in items {
        if let Variable::Object(object) = item {
            for child in object.borrow().values().filter(|v| handle(v).is_some()) {
                descendants(child, seen);
            }
        }
    }
}

// Only storage survives a parent boundary. The shape ID describes keys
// and order, never the handles currently occupying those slots.
#[derive(Default)]
pub(super) struct Promotion {
    targets: Handles,
    nested: Handles,
    last: Option<u64>,
    reused: usize,
    retired: usize,
}

impl Promotion {
    pub fn finish(self) {
        if self.reused != 0 {
            Census::domain("member alias sets reused", self.reused, 0);
        }
        if self.retired != 0 {
            Census::domain("member alias sets retired", self.retired, 0);
        }
    }
}

// A container held outside this request is not an alias in its store.
// Check only other paths in this row. A sole item handle can be observed
// through its containing array, but never through a separate path to it.
pub(super) fn independent<'a>(
    list: Option<&Variable>,
    items: impl ExactSizeIterator<Item = &'a Variable> + Clone,
    scratch: &mut Promotion,
    observed: impl FnOnce(&Handles) -> bool,
) -> bool {
    // An empty list can still be observed through another path. Only a
    // span without a stored outer receiver is independent by construction.
    if items.len() == 0 && list.is_none() {
        return true;
    }
    let Promotion {
        targets,
        nested: seen,
        last,
        reused,
        retired,
    } = scratch;
    // Clearing a hash table costs capacity. Bound that work by the new
    // span plus its outer list, allowing slack for normal table growth.
    let limit = items.len().saturating_add(1).saturating_mul(4);
    let mut reset = |ids: &mut Handles| {
        if ids.capacity() > limit {
            *ids = Handles::default();
            *retired += 1;
        } else if !ids.is_empty() {
            ids.clear();
            *reused += 1;
        }
    };
    reset(targets);
    if let Some(id) = list.and_then(handle) {
        targets.insert(id);
    }
    let mut nested = false;
    for item in items.clone() {
        // A null ordinal evaluates the body but cannot receive a store.
        // An empty object *can* be written and still needs every alias
        // check, including a repeated occurrence inside this same array.
        if matches!(item, Variable::Null) {
            continue;
        }
        let Variable::Object(object) = item else {
            return false;
        };
        if (list.is_none() || Rc::strong_count(object) > 1)
            && !targets.insert(Rc::as_ptr(object).cast())
        {
            return false;
        }
        let object = object.borrow();
        if let Some((shape, values)) = object.slots() {
            if !super::layout::Item::plain_slots(shape, values.len(), last) {
                return false;
            }
            nested = nested || values.iter().any(|value| handle(value).is_some());
        } else {
            let mut scanned = 0;
            let plain = object.iter().all(|(key, value)| {
                scanned += 1;
                nested |= handle(value).is_some();
                DotPath::plain(key)
            });
            super::layout::count("list dictionary guard keys", scanned);
            if !plain {
                return false;
            }
        }
    }
    if nested {
        reset(seen);
        nested_handles(items, seen);
        if !seen.is_disjoint(targets) {
            return false;
        }
    }
    // The caller may also enforce row admission when the span has only
    // null items. Only the alias query itself can skip an empty target set.
    !observed(targets)
}

// Publication needs only the existence of a handle in a row. Alias
// protection wants every descendant. Both traverse the same storage.
enum Search<'s> {
    First,
    Matches(Targets<'s>, &'s mut Reach),
    Collect(&'s mut Handles),
    // An identical stored root already proves identity of its descendants.
    // Ask for the source index only after encountering an actual handle.
    Outside(&'s mut dyn FnMut(Handle) -> bool),
}

struct Probe<'s> {
    search: Search<'s>,
    inspected: usize,
}

impl<'s> Search<'s> {
    fn visit<T>(self, visit: impl FnOnce(&mut Probe<'s>) -> T) -> T {
        let mut probe = Probe {
            search: self,
            inspected: 0,
        };
        let result = visit(&mut probe);
        if probe.inspected != 0 {
            Census::domain("identity row cells inspected", probe.inspected, 0);
        }
        result
    }
}

impl Probe<'_> {
    fn converted(&mut self, value: Variable) -> bool {
        // Conversion can build a temporary shell around stored children.
        // Its address can be recycled by the next conversion. A previous
        // visit to that address must not hide the new shell's descendants.
        self.inspected += 1;
        let Some(id) = handle(&value) else {
            return false;
        };
        match &mut self.search {
            Search::Matches(targets, work) => {
                let mut local = Reach::default();
                let found = local.reaches(&value, id, *targets, 0);
                work.visited += local.visited;
                work.lists += local.lists;
                found
            }
            Search::Collect(ids) => {
                ids.extend(all(&value));
                false
            }
            // A transient snapshot cannot prove forwarding between two
            // conversions. Unchanged physical leaves bypass this probe.
            Search::First | Search::Outside(_) => true,
        }
    }

    fn found(&mut self, value: &Variable) -> bool {
        self.inspected += 1;
        let Some(id) = handle(value) else {
            return false;
        };
        match &mut self.search {
            Search::First => true,
            Search::Matches(targets, work) => work.reaches(value, id, *targets, 0),
            Search::Outside(missing) => missing(id),
            Search::Collect(ids) => {
                descendants(value, ids);
                false
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Targets<'s> {
    Aliases(&'s Handles),
    // Only arrays are hydrated. Sole owners can still share the same
    // backing column, but cannot occur inside another stored value.
    Lists(&'s [Handle], bool),
}

impl Targets<'_> {
    fn contains(self, value: &Variable, id: Handle, lists: &mut usize) -> bool {
        match self {
            Self::Aliases(ids) => ids.contains(&id),
            Self::Lists(ids, _) if matches!(value, Variable::Array(_)) => {
                *lists += 1;
                ids.contains(&id)
            }
            Self::Lists(..) => false,
        }
    }
}

// Shallow rows borrow their children without a directory or a work
// stack. Deeper branches share a single cycle-safe walk per probe.
#[derive(Default)]
struct Reach {
    visited: usize,
    lists: usize,
    deep: Option<Handles>,
}

impl Reach {
    fn reaches(&mut self, value: &Variable, id: Handle, targets: Targets<'_>, depth: u8) -> bool {
        // After the root and its immediate children, remember shared
        // subgraphs even before hitting the recursion limit.
        let shared = depth > 1
            && match value {
                Variable::Array(items) => Rc::strong_count(items) > 1,
                Variable::Object(object) => Rc::strong_count(object) > 1,
                _ => false,
            };
        if shared || depth == 4 {
            let deep = self.deep.get_or_insert_with(Handles::default);
            return walk(value, deep, |value, id| {
                self.visited += 1;
                targets.contains(value, id, &mut self.lists)
            });
        }
        self.visited += 1;
        if targets.contains(value, id, &mut self.lists) {
            return true;
        }
        if matches!(targets, Targets::Lists(_, false)) {
            return false;
        }
        let found = |child: &Variable| {
            handle(child).is_some_and(|id| self.reaches(child, id, targets, depth + 1))
        };
        match value {
            Variable::Object(object) => object.borrow().values().any(found),
            Variable::Array(items) => items.borrow().iter().any(found),
            _ => false,
        }
    }
}

pub(crate) fn shared_receivers<'a>(
    data: &Data<'_>,
    row: usize,
    receivers: impl Iterator<Item = (usize, &'a Variable)>,
    flat_pools: &[u64],
) -> bool {
    let mut ids = smallvec::SmallVec::<[Handle; 2]>::new();
    let mut slots = smallvec::SmallVec::<[usize; 2]>::new();
    let mut nested = false;
    for (slot, value) in receivers {
        let Variable::Array(array) = value else {
            continue;
        };
        let id = Rc::as_ptr(array).cast();
        if ids.contains(&id) {
            return true;
        }
        ids.push(id);
        slots.push(slot);
        // A sole Rc can still be exposed twice via the very same Any
        // slice. Only a second stored handle can appear inside an object.
        nested |= Rc::strong_count(array) > 1;
    }
    if ids.is_empty() {
        return false;
    }
    let mut work = Reach::default();
    let shared = data.fields.iter().enumerate().any(|(other, (_, leaf))| {
        if slots.contains(&other) || primitive(leaf) {
            return false;
        }
        // An admitted flat pool can contain objects, but none of their
        // members is an array. Its own array still needs an identity test.
        let descend = nested && !Bits::get(flat_pools, other);
        Search::Matches(Targets::Lists(&ids, descend), &mut work)
            .visit(|probe| observed_handles(leaf, row, probe))
    });
    Census::domain("reference ID sibling probes", 1, 0);
    Census::domain("reference ID handles visited", work.visited, 0);
    Census::domain("reference ID arrays probed", work.lists, 0);
    shared
}

pub(super) fn selected_handles(leaf: &Leaf<'_>) -> bool {
    if let Leaf::Picked(pick) = leaf {
        if primitive(pick.parts().0) {
            return false;
        }
    }
    Search::First.visit(|probe| (0..leaf.len()).any(|row| observed_handles(leaf, row, probe)))
}

pub(super) fn stores_handle(leaf: &Leaf<'_>, row: usize) -> bool {
    Search::First.visit(|probe| observed_handles(leaf, row, probe))
}

// Only use a constant-time storage proof to skip an entire span. A view
// may stitch many sources together, and asking for a dated column's type
// can convert unrelated rows. Resolve those at their selected origin.
fn primitive(leaf: &Leaf<'_>) -> bool {
    match leaf {
        Leaf::Input(input) => primitive_column(input.column),
        Leaf::Typed(array) => primitive_column(array.column()),
        Leaf::Joined(_) => true,
        _ => false,
    }
}

fn primitive_column(column: Column<'_>) -> bool {
    !matches!(
        column.values,
        Values::Any(_)
            | Values::List { .. }
            | Values::Struct { .. }
            | Values::Dict {
                values: Dictionary::Any(_) | Dictionary::Column(_),
                ..
            }
    )
}

// Native shells are fresh on each conversion, so they cannot alias a
// receiver. Visit only stored handles in this row, including list spans.
// Considering a shadowed field here is conservative for promotion.
fn native_handles(column: Column<'_>, row: usize, seen: &mut Probe<'_>) -> bool {
    // Foreign numeric and temporal buffers have no handles. Resolving them
    // would normalize the whole column for a single identity lookup.
    if primitive_column(column) || !column.valid(row) {
        return false;
    }
    if let Values::Any(values) = column.values {
        return values.get(row).is_some_and(|value| seen.found(value));
    }
    native_children(column, row, seen)
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn native_children(column: Column<'_>, row: usize, seen: &mut Probe<'_>) -> bool {
    match column.values {
        Values::Dict { values, .. } => column
            .code(row)
            .is_some_and(|code| native_handles(values.column(), code, seen)),
        Values::List { child, .. } => {
            let child = child.column();
            !primitive_column(child)
                && column
                    .list_range(row)
                    .is_some_and(|(a, b)| (a..b).any(|at| native_handles(child, at, seen)))
        }
        Values::Struct { fields, .. } => fields
            .iter()
            .any(|(_, field)| native_handles(*field, row, seen)),
        _ => false,
    }
}

fn observed_handles(leaf: &Leaf<'_>, row: usize, seen: &mut Probe<'_>) -> bool {
    observed_at(leaf, row, seen, None)
}

#[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
fn observed_at(
    leaf: &Leaf<'_>,
    row: usize,
    seen: &mut Probe<'_>,
    parent: Option<&OccurrencePath>,
) -> bool {
    let mut path = None;
    let origin = if leaf.plain_lists() {
        path.get_or_insert_with(|| parent.cloned().unwrap_or_default())
            .extend(leaf, row)
    } else {
        leaf.origin(row)
    };
    let Some((base, at)) = origin else {
        return false;
    };
    match base {
        Leaf::Records(records) => {
            let Some((start, end)) = records.range(at) else {
                return false;
            };
            let nulls = records.nulls();
            // Reachable handles are a set. Each unique field carries
            // the union of its insertion masks, even after reordering.
            for (_, field, present) in records.receivers() {
                if primitive(field) {
                    continue;
                }
                for i in start..end {
                    if Bits::get(present, i)
                        && !nulls.as_ref().is_some_and(|b| Bits::get(b, i))
                        && observed_handles(field, i, seen)
                    {
                        return true;
                    }
                }
            }
            false
        }
        Leaf::List(list) => {
            if let Some(value) = path.as_ref().and_then(|path| path.lent(list, at)) {
                return seen.found(&value);
            }
            !primitive(&list.child)
                && list.range(at).is_some_and(|(a, b)| {
                    (a..b).any(|item| observed_handles(&list.child, item, seen))
                })
        }
        // Conversion can replace handles. Only the effective value is
        // observable, and only this selected row needs to be converted.
        Leaf::Dated(dated) => seen.converted(dated.materialize(at)),
        Leaf::Object(object) => object
            .receivers()
            .any(|field| observed_at(field, at, seen, path.as_ref())),
        Leaf::Input(input) => native_handles(input.column, at, seen),
        Leaf::Typed(typed) => native_handles(typed.column(), at, seen),
        Leaf::Joined(_) => false,
        Leaf::Any(values) => values.get(at).is_some_and(|value| seen.found(value)),
        _ => unreachable!("origin peels selections"),
    }
}

fn siblings<'s, 'a: 's>(
    data: &'s Data<'a>,
    writing: Option<&'s str>,
) -> impl Iterator<Item = &'s Leaf<'a>> {
    data.fields.iter().filter_map(move |(key, leaf)| {
        (Some(key.as_ref()) != writing && !primitive(leaf)).then_some(leaf)
    })
}

fn collect(data: &Data<'_>, row: usize, writing: Option<&str>) -> Handles {
    let mut seen = Handles::default();
    Search::Collect(&mut seen).visit(|probe| {
        for leaf in siblings(data, writing) {
            observed_handles(leaf, row, probe);
        }
    });
    seen
}

fn aliases<'s, 'a: 's>(
    mut fields: impl Iterator<Item = &'s Leaf<'a>>,
    row: usize,
    ids: &Handles,
) -> bool {
    if ids.is_empty() {
        return false;
    }
    let mut work = Reach::default();
    let found = Search::Matches(Targets::Aliases(ids), &mut work)
        .visit(|probe| fields.any(|leaf| observed_handles(leaf, row, probe)));
    if work.visited != 0 {
        Census::movement("alias handles visited", work.visited, 0);
    }
    found
}

pub(super) fn observes(data: &Data<'_>, row: usize, writing: Option<&str>, ids: &Handles) -> bool {
    aliases(siblings(data, writing), row, ids)
}

// The mapped return binder preserves the versions of stored children.
// Their descendants can still point back to another item's shell. Also
// inspect sibling paths, even for an empty array or two paths that share
// the same physical leaf without incrementing a Variable's reference count.
pub(super) fn private_shells(
    parent: &Data<'_>,
    row: usize,
    path: &str,
    array: Option<&Variable>,
    items: &[Variable],
    nested: bool,
    caller: Option<Observer<'_>>,
) -> bool {
    let mut visible = if matches!(parent.fields.as_slice(), [(key, _)] if key.as_ref() == path) {
        Handles::default()
    } else {
        // An opaque parent can hold the list and other aliases in one field.
        collect(parent, row, Some(path))
    };
    if nested {
        nested_handles(items, &mut visible);
    }
    if array.is_some_and(|array| handle(array).is_none_or(|id| visible.contains(&id))) {
        return false;
    }
    let mut shells = Handles::default();
    for item in items {
        let Variable::Object(object) = item else {
            return false;
        };
        let id = Rc::as_ptr(object).cast();
        if visible.contains(&id)
            || (caller.is_some() || Rc::strong_count(object) > 1) && !shells.insert(id)
        {
            return false;
        }
    }
    // A transferred parent can still have a live sibling in its caller.
    // Probe the entire list once, including aliases to the array itself.
    if let Some(observe) = caller {
        if let Some(id) = array.and_then(handle) {
            shells.insert(id);
        }
        return !observe(row, path, &shells);
    }
    true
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
            locate(&leaf.materialize(row), path, tree, &mut result);
        }
        result
    }
}

pub(super) fn handles(data: &Data<'_>, row: usize) -> Handles {
    collect(data, row, None)
}

// Only a linked sibling producer binds these sources. Keep the selected
// physical handles, without cloning the argument record or retaining
// scalar columns. Memoization and invalidation use the same coordinates.
pub(super) struct MemoInput<'a>(smallvec::SmallVec<[Leaf<'a>; 2]>);

// A deterministic child can still allocate a fresh mutable result.
// Only a value admitted against this invocation's sources can be published
// twice, including when the first write occurs after returning to the user.
pub(super) struct Reusable<'a> {
    input: MemoInput<'a>,
    result: Data<'a>,
    excluded: Option<Box<Excluded>>,
}

// Present only for mixed waves. A later aliasing write can retire more
// rows. Bind both directions of the selection once per unchanged mask.
struct Excluded {
    bits: Vec<u64>,
    count: usize,
    bound: OnceCell<Rc<Scatter>>,
}

impl Excluded {
    fn prefix(rows: usize, count: usize) -> Box<Self> {
        let mut bits = Bits::ones(count);
        bits.resize(rows.div_ceil(64), 0);
        Box::new(Self {
            bits,
            count,
            bound: OnceCell::new(),
        })
    }

    fn add(&mut self, row: usize) {
        debug_assert!(!Bits::get(&self.bits, row));
        Bits::on(&mut self.bits, row);
        self.count += 1;
        self.bound.take();
    }

    fn bind(&self, rows: usize) -> &Rc<Scatter> {
        self.bound.get_or_init(|| {
            Census::domain("child residual rows", self.count, size_of::<usize>());
            Census::domain("child return positions", rows, size_of::<(usize, usize)>());
            Rc::new(Scatter::new(rows, Bits::rows(&self.bits).collect()))
        })
    }
}

impl<'a> MemoInput<'a> {
    pub fn bind(input: &Data<'a>) -> Self {
        Self(
            input
                .fields
                .iter()
                .filter(|(_, leaf)| leaf.dynamic_storage())
                .map(|(_, leaf)| leaf.clone())
                .collect(),
        )
    }

    fn index(&self, row: usize, ids: &mut Handles) {
        ids.clear();
        Search::Collect(ids).visit(|probe| {
            for leaf in &self.0 {
                observed_handles(leaf, row, probe);
            }
        });
    }

    pub fn admit(self, result: &Data<'a>) -> Option<Reusable<'a>> {
        // Unchanged physical columns, including their row selections, are
        // already forwarded. A changed ordinal just falls back to the
        // value check, avoiding a search across a wide input per output.
        let check: smallvec::SmallVec<[_; 2]> = result
            .fields
            .iter()
            .map(|(_, leaf)| leaf)
            .filter(|leaf| leaf.dynamic_storage())
            .enumerate()
            .filter_map(|(i, leaf)| (!self.0.get(i).is_some_and(|v| v.same(leaf))).then_some(leaf))
            .collect();
        let mut excluded = None;
        if !check.is_empty() && result.rows != 0 {
            let mut sources = Handles::default();
            let mut fresh = |row| {
                let mut indexed = false;
                let mut missing = |id: Handle| {
                    if self.0.is_empty() {
                        return true;
                    }
                    if !indexed {
                        self.index(row, &mut sources);
                        indexed = true;
                    }
                    !sources.contains(&id)
                };
                Search::Outside(&mut missing)
                    .visit(|probe| check.iter().any(|leaf| observed_handles(leaf, row, probe)))
            };
            // Delay allocating a mask until both kinds have occurred.
            // Every row is checked exactly once, including a fresh prefix.
            let mut rows = 0..result.rows;
            let Some(first) = rows.find(|&row| !fresh(row)) else {
                Census::domain("fresh child result", result.rows, 0);
                return None;
            };
            if first != 0 {
                excluded = Some(Excluded::prefix(result.rows, first));
            }
            for row in rows.filter(|&row| fresh(row)) {
                excluded
                    .get_or_insert_with(|| Excluded::prefix(result.rows, 0))
                    .add(row);
            }
            if let Some(rows) = &excluded {
                Census::domain("fresh child result", rows.count, 0);
            }
        }
        Some(Reusable {
            input: self,
            result: result.clone(),
            excluded,
        })
    }
}

impl<'a> Reusable<'a> {
    pub fn rows(&self) -> usize {
        self.result.rows
    }

    // The base is publishable only after replacing any excluded rows.
    pub fn replay(&self) -> (&Data<'a>, Option<&Rc<Scatter>>) {
        (
            &self.result,
            self.excluded.as_ref().map(|m| m.bind(self.rows())),
        )
    }

    // The caller retires the entire entry once no usable rows remain.
    pub fn invalidate(&mut self, row: usize) -> bool {
        Census::domain("invalidated child", 1, 0);
        let rows = self.rows();
        if rows == 1 {
            return true;
        }
        let excluded = self
            .excluded
            .get_or_insert_with(|| Excluded::prefix(rows, 0));
        excluded.add(row);
        excluded.count == rows
    }

    pub fn excluded(&self, row: usize) -> bool {
        self.excluded
            .as_ref()
            .is_some_and(|m| Bits::get(&m.bits, row))
    }

    pub fn observes(&self, row: usize, ids: &Handles) -> bool {
        // Every reusable handle was proved reachable from the argument.
        // A write to any dependency invalidates even a scalar result.
        if self.input.0.is_empty() || self.excluded(row) {
            return false;
        }
        aliases(self.input.0.iter(), row, ids)
    }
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

    pub fn record(&self, mut changes: Changes) {
        if let Some(log) = &self.redirects {
            if !changes.rows.is_empty() {
                // Keep each activation's redirects searchable by its local
                // request. Preserve encounter order for equal destinations.
                if !changes.rows.is_sorted_by_key(|change| change.original) {
                    changes.rows.sort_by_key(|change| change.original);
                }
                log.borrow_mut().push(changes);
            }
        }
    }

    // Before return the caller still holds the old names. A private
    // receiver waiting to be redirected must keep its identity until then.
    pub fn pending(&self, row: usize, ids: &Handles) -> bool {
        self.redirects.as_ref().is_some_and(|log| {
            log.borrow().iter().any(|changes| {
                let start = changes.rows.partition_point(|change| change.original < row);
                changes.rows[start..]
                    .iter()
                    .take_while(|change| change.original == row)
                    .any(|change| {
                        change.known.values().any(|(_, value)| {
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
            let values: Vec<_> = fields.iter().map(|leaf| leaf.materialize(row)).collect();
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

enum Receivers {
    Write(Handles),
    Hydrate(Handle),
}

struct Row {
    local: usize,
    original: usize,
    wanted: Receivers,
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
        let direct = match &self.wanted {
            Receivers::Write(ids) => ids.contains(&id),
            Receivers::Hydrate(target) => id == *target,
        };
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
            let counter = match (&self.wanted, direct) {
                (_, false) => "alias ancestor",
                (Receivers::Write(_), true) => "private receiver",
                (Receivers::Hydrate(_), true) if value.is_array() => {
                    "reference list receivers isolated"
                }
                (Receivers::Hydrate(_), true) => "reference object receivers isolated",
            };
            Census::domain(counter, 1, 0);
        }
        self.known.get_mut(&id).unwrap().1 = result.clone();
        result
    }
}

// Ordered input edits use the same receiver memo as VM writes. Each
// following edit sees earlier replacements, including at an unrelated
// alias. This log belongs to one request and is dropped before execution.
#[derive(Default)]
pub(crate) struct InputEdits(Vec<Row>);

// The directory indexes the original pool. During a fill, only preceding
// edits can be followed safely. A change in the newest memo means the
// pool object is the receiver itself or an ancestor reaching it. Inserting
// that replacement would close a cycle. Keep its previous shell instead.
// The complete redirect chain remains authoritative for every other alias.
pub(crate) struct Hydration<'a> {
    pub(crate) receiver: Variable,
    previous: &'a [Row],
    latest: &'a Row,
}

impl Hydration<'_> {
    pub(crate) fn item<'a>(&'a self, source: &'a Variable) -> Variable {
        // Isolation already visited the input graph once per receiver.
        // Probe those memo entries only. Repeated IDs share the same
        // predecessor, even when it contains the original ID list.
        let mut item = source;
        for edit in self.previous {
            if let Some((_, Some(next))) = handle(item).and_then(|id| edit.known.get(&id)) {
                item = next;
            }
        }
        if cfg!(test) || Census::on() {
            if handle(item).is_some_and(|id| {
                self.latest
                    .known
                    .get(&id)
                    .is_some_and(|(_, next)| next.is_some())
            }) {
                Census::domain("reference cycle edges frozen", 1, 0);
            }
            Census::domain("reference item versions bound", 1, 0);
            Census::domain("reference prior edits probed", self.previous.len(), 0);
        }
        item.clone()
    }
}

impl InputEdits {
    fn redirect(&mut self, source: &Variable) -> Option<Variable> {
        let mut current = None;
        for edit in &mut self.0 {
            if let Some(updated) = edit.redirect(current.as_ref().unwrap_or(source)) {
                current = Some(updated);
            }
        }
        current
    }

    // A fresh shell is isolated before insertion, never after modifying
    // the source. Resolve ancestors with the same memo as sibling paths.
    pub(crate) fn isolate(&mut self, root: &mut Variable, receiver: &Variable) -> Hydration<'_> {
        let id = handle(receiver).expect("mutable input receiver");
        let mut edit = Row {
            local: 0,
            original: 0,
            wanted: Receivers::Hydrate(id),
            known: HashMap::default(),
        };
        let private = edit.redirect(receiver).expect("detached input receiver");
        *root = edit.redirect(root).expect("reachable input receiver");
        Census::domain("reference hydration handles visited", edit.known.len(), 0);
        self.0.push(edit);
        let (latest, previous) = self.0.split_last().unwrap();
        Hydration {
            receiver: private,
            previous,
            latest,
        }
    }

    pub(crate) fn install(data: &mut Data<'_>, mut rows: Vec<(usize, Self)>) {
        rows.retain(|(_, edits)| !edits.0.is_empty());
        if rows.is_empty() {
            return;
        }
        for (_, field) in data.fields.values_mut() {
            if !contains_handles(field) {
                continue;
            }
            let mut cells = Vec::new();
            for (at, edits) in &mut rows {
                if !field.present_at(*at) {
                    continue;
                }
                if let Some(value) = edits.redirect(&field.materialize(*at)) {
                    cells.push((*at, value));
                }
            }
            if !cells.is_empty() {
                Census::domain("input alias cells", cells.len(), size_of::<Variable>());
                *field = field.replace_present(data.rows, cells);
            }
        }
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
            wanted: Receivers::Write(wanted),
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
        for (_, leaf) in data.fields.values_mut() {
            if !contains_handles(leaf) {
                continue;
            }
            let mut replacements = Vec::new();
            for row in &mut self.rows {
                for at in positions(row) {
                    if let Some(value) = row.redirect(&leaf.materialize(at)) {
                        replacements.push((at, value));
                    }
                }
            }
            if replacements.is_empty() {
                continue;
            }
            Census::domain("alias cells", replacements.len(), size_of::<Variable>());
            *leaf = leaf.replace_present(data.rows, replacements);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::inspect::{self, ColumnEvent::Domain};
    use super::*;
    use serde_json::json;

    #[test]
    fn aliases_stop_at_the_first_selected_hit_without_hiding_the_same_backing() {
        let values = [Variable::from_array(Vec::new())];
        let leaf = Leaf::input(Column::new(Values::Any(&values)), 1);
        let data = Data::from_fields(
            1,
            vec![
                ("writing".into(), leaf.clone()),
                ("other".into(), leaf.clone()),
                ("later".into(), leaf),
            ],
        );
        let ids = all(&values[0]);
        inspect::record_columns();
        assert!(observes(&data, 0, Some("writing"), &ids));
        assert_eq!(
            inspect::columns(),
            [Domain("identity row cells inspected", 1)]
        );
        // The same array is reachable via two slots with just one Rc.
        let shared = || shared_receivers(&data, 0, std::iter::once((0, &values[0])), &[0b110]);
        assert!(shared());
        let held = values[0].clone();
        assert!(shared());
        drop(held);
        let memo = MemoInput::bind(&data).admit(&data).unwrap();
        assert!(memo.observes(0, &ids));
        assert!(!memo.observes(0, &Handles::default()));
        assert!(!observes(
            &Data::one("writing".into(), data.fields[0].1.clone()),
            0,
            Some("writing"),
            &ids
        ));
    }

    #[test]
    fn hydration_tests_only_arrays_and_keeps_shallow_search_borrowed() {
        let target = Variable::from_array(Vec::new());
        let ids = [handle(&target).unwrap()];
        let pool = Variable::from_array(
            (0..150)
                .map(|id| Variable::from(json!({"id":id, "price":3})))
                .collect(),
        );
        for (nested, count) in [(false, 1), (true, 151)] {
            let mut work = Reach::default();
            assert!(!work.reaches(
                &pool,
                handle(&pool).unwrap(),
                Targets::Lists(&ids, nested),
                0
            ));
            assert_eq!((work.visited, work.lists), (count, 1));
            assert!(work.deep.is_none());
        }
        let shared = Variable::from_array(vec![target]);
        let mut work = Reach::default();
        assert!(work.reaches(
            &shared,
            handle(&shared).unwrap(),
            Targets::Lists(&ids, true),
            0
        ));
        assert_eq!((work.visited, work.lists), (2, 2));
        assert!(work.deep.is_none());
    }

    #[test]
    fn deep_shared_cycles_are_bounded_and_conversions_have_independent_visits() {
        let target = Variable::empty_object();
        let ids = all(&target);
        let cycle = Variable::from_array(Vec::new());
        let items = cycle.as_array().unwrap();
        items.borrow_mut().push(cycle.clone());
        let mut chain = vec![cycle];
        for _ in 0..1024 {
            let child = chain.last().unwrap().clone();
            chain.push(Variable::from_array(vec![child.clone(), child]));
        }
        let root = chain.last().unwrap();
        let mut work = Reach::default();
        assert!(!work.reaches(root, handle(root).unwrap(), Targets::Aliases(&ids), 0));
        assert!(work.visited <= chain.len() + 2);
        assert!(work.deep.is_some());
        // The first conversion cannot suppress a later effective value
        // even when the containing addresses coincide.
        Search::Matches(Targets::Aliases(&ids), &mut work).visit(|probe| {
            assert!(!probe.converted(root.clone()));
            items.borrow_mut().push(target);
            assert!(probe.converted(root.clone()));
        });
        assert!(observes(&Data::whole(vec![root.clone()]), 0, None, &ids));
        items.borrow_mut().clear();
        // Keep the test teardown itself iterative.
        while chain.pop().is_some() {}
    }
}
