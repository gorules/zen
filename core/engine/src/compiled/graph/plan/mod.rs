mod diamonds;
use diamonds::{Diamond, Diamonds};
mod lists;
mod operands;
use crate::compiled::vm::{Code, Inst};
use operands::*;
mod run;
pub(crate) use run::{Parents, PlanOutcome};

pub(super) struct Receiver<'r> {
    pub parents: Parents<'r>,
    pub links: Option<&'r Arc<subgraphs::Subgraphs>>,
}
pub(crate) mod refusal;
pub(crate) mod subgraphs;
#[cfg(test)]
mod switches;
mod view;

use crate::compiled::content::Content;
use crate::compiled::core::segments::{BranchBudget, Children};
use crate::compiled::graph::call::Call;
use crate::compiled::graph::schedule::{End, Outcome, Segment};
use crate::compiled::graph::{Body, CompiledGraph, Condition, Kind, Step, Transform};
use crate::compiled::leaf::Literal;
use crate::compiled::table::Table;
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::model::DecisionNodeKind;
use petgraph::prelude::NodeIndex;
use refusal::{ChildRefusal, Hosted, Refusal};
use std::sync::{Arc, OnceLock, RwLock};
use subgraphs::{Closure, Subgraphs};
use view::{Level, Masks, Node, Ref, Resolved, Shape, SlotId, Slots, M};
use zen_expression::lane::{
    Binding as Site, Columns, Const, Dictionary, Kind as LaneKind, LaneProgram, Values,
};
use zen_types::decision::{DecisionNodeContent, TransformExecutionMode};

type Bound = Arc<Result<Arc<SegPlan>, Refusal>>;
struct Expression<'s> {
    program: &'s LaneProgram,
    keys: &'s [Arc<str>],
    empty: &'s [bool],
    entries: &'s [(Arc<str>, Arc<str>)],
    opaque: bool,
}

pub(crate) struct Plan {
    diamonds: OnceLock<Option<Diamonds>>,
    pub(super) shared_writes: bool,
    roots: RwLock<Vec<Root>>,
}

struct Root {
    layout: Arc<Layout>,
    bound: Bound,
    closure: Closure,
    nested: bool,
}

#[derive(PartialEq, Eq, Clone)]
pub(crate) struct Layout {
    clean: bool,
    columns: Vec<(Arc<str>, Shape)>,
    // A nested plan can inherit conditional insertion order. Only the field
    // indices belong in the cache key. The parent binds fresh masks per run.
    order: Vec<FieldOrder>,
}

#[derive(PartialEq, Eq, Clone)]
struct FieldOrder {
    path: Vec<usize>,
    fields: Vec<usize>,
}

#[derive(Clone)]
pub(crate) enum Source {
    Input(usize),
    Op,
    // A dynamic merge hides the fields of the previous write. Keep its
    // literal deletions so the next patch has the same rules as a flat plan.
    Patched(Arc<[Arc<str>]>),
}

#[derive(Clone)]
pub(crate) struct SlotInfo {
    pub shape: Shape,
    pub source: Source,
}

#[derive(Clone, Copy)]
pub(crate) enum Program {
    Expression,
    Condition(usize),
    Field,
}

pub(crate) struct LaneOp {
    pub node: NodeIndex,
    pub program: Program,
    pub reads: Vec<(Arc<str>, Ref)>,
    pub bound: Vec<Site>,
    pub outs: Vec<SlotId>,
    list: Option<Box<lists::Projection>>,
    pub uniform: bool,
    pub stable: bool,
    pub specialized: OnceLock<Option<LaneProgram>>,
    pub own: Option<Box<Reduced>>,
    pub scope: Option<Box<Scoped>>,
}

pub(crate) struct Scoped {
    pub input: Ref,
    pub nodes: Option<Vec<(Arc<str>, Ref)>>,
}

#[derive(Clone, Copy)]
enum Origin<'v> {
    View(&'v Node, Option<&'v str>),
    Value(Ref),
    // The recognized list grammar reads a plain property path and possibly
    // maps member fields. It cannot access the caller's node history.
    List(Ref),
}

enum Read {
    Column(Ref),
    Absent,
    Row,
}

enum Placed {
    Missing,
    Found(Arc<Node>, String),
    Row,
}

pub(crate) struct Reduced {
    pub program: LaneProgram,
    pub entries: Box<[(Arc<str>, Arc<str>)]>,
}

pub(crate) struct TableOp {
    pub node: NodeIndex,
    pub reads: Vec<(Arc<str>, Option<Ref>)>,
    pub outs: Vec<SlotId>,
    pub present: Vec<M>,
    pub matched: M,
    pub mode: TableMode,
    pub scope: Option<Box<Scoped>>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum TableMode {
    First,
    Collected,
    Rows,
}

pub(crate) struct ChildKey {
    pub path: Arc<str>,
    // A switch can finish with different keys on each branch.
    pub child: Option<Ref>,
    pub out: SlotId,
    pub present: M,
    pub empty: bool,
}

pub(crate) struct EachChild {
    // Item fields can specialize the callee after the parent was linked.
    // The common layout is monomorphic. Other layouts share Plan's cache.
    body: OnceLock<(Arc<Layout>, Arc<SegPlan>)>,
    stack: Arc<[Arc<str>]>,
    node: NodeIndex,
    list: Ref,
    empty_default: bool,
    inherited: bool,
    objects: Box<[Arc<str>]>,
    item_context: bool,
    nodes: Option<Vec<(Arc<str>, Ref)>>,
    content: Arc<Content>,
    out: SlotId,
}

pub(crate) struct ChildOp {
    inherited: bool,
    pub node: NodeIndex,
    pub view: Node,
    // A sparse object can be missing on some rows. The original input is
    // needed only if selecting the argument must go through the row ABI.
    caller: Option<Box<Node>>,
    pub nodes: Option<Vec<(Arc<str>, Ref)>>,
    pub content: Arc<Content>,
    pub root: Arc<SegPlan>,
    pub layout: Arc<Layout>,
    pub columns: Vec<Ref>,
    pub order: Vec<M>,
    pub keys: Vec<ChildKey>,
    // An earlier call in this segment can supply the result if both
    // execute on the same live rows and there is no observer.
    repeatable: bool,
    previous: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinMode {
    Merge,
    Ending,
}

// The child ABI owns its selector and call site even when the argument
// must travel as a complete value. A missing target carries its load failure.
struct Invoke {
    receiver: RowsOp,
    target: DecisionNodeContent,
    callee: Result<Arc<Content>, Arc<super::batched::Failure>>,
}

pub(crate) struct RowsOp {
    pub node: NodeIndex,
    pub view: Node,
    pub nodes: Option<Vec<(Arc<str>, Ref)>>,
    pub out: SlotId,
    pub refusal: Refusal,
}

pub(crate) enum SegEnd {
    Finish(Vec<(Arc<str>, Ref)>),
    Switch {
        first: bool,
        split: [M; 2],
        ids: Vec<Arc<str>>,
        // Predicate output order and static hits use the authored edge
        // indices. Constant-false and unreachable edges need no bytecode.
        tests: Vec<usize>,
        always: Vec<usize>,
        children: Children<Vec<u64>, Bound>,
    },
}

pub(crate) struct SegPlan {
    // The current split controls event visibility, even if a later projection
    // discards the branch-specific column order.
    diamond: Option<Diamond>,
    pool: Box<Pool>,
    // Unabridged code retains the registers and call boundaries visible in
    // traces. Specialization removes those boundaries for eligible callers.
    plain: Code,
    optimized: Option<(Code, u8)>,
    pub segment: Arc<Segment>,
    pub slots: Vec<SlotInfo>,
    pub masks: Masks,
    pub end: SegEnd,
    order: Vec<Diamond>,
    pub hosted: Vec<Refusal>,
    views: Vec<(NodeIndex, Arc<Node>)>,
    joins: Vec<(NodeIndex, Node)>,
    arrays: Vec<NodeIndex>,
    results: Vec<(NodeIndex, Node)>,
    nested: Nested,
}

#[derive(Clone, Default)]
struct Nested {
    independent: bool,
    shared_writes: bool,
    subgraphs: Option<Arc<Subgraphs>>,
    stack: Arc<[Arc<str>]>,
}

struct Builder<'g> {
    graph: &'g CompiledGraph,
    masks: Masks,
    catalog: Catalog,
    views: Vec<(NodeIndex, Arc<Node>)>,
    arrays: Vec<NodeIndex>,
    results: Vec<(NodeIndex, Node)>,
    objects: ahash::HashMap<Node, Ref>,
    hosted: Vec<Refusal>,
    null: Option<SlotId>,
    nested: Nested,
}

#[derive(Default)]
struct Catalog {
    slots: Vec<SlotInfo>,
    ops: Vec<Inst>,
    pool: Box<Pool>,
}

impl Catalog {
    fn detach_inputs(&mut self) {
        for slot in 0..self.slots.len() {
            let info = &self.slots[slot];
            if matches!(info.source, Source::Input(_)) && info.shape == Shape::Dyn {
                self.emit(slot as SlotId);
            }
        }
    }

    fn slot(&mut self, shape: Shape) -> SlotId {
        self.slots.push(SlotInfo {
            shape,
            source: Source::Op,
        });
        (self.slots.len() - 1) as SlotId
    }

    fn picked(&self, a: Ref, b: Ref) -> Shape {
        match (self.shape(a.slot), self.shape(b.slot)) {
            (x, y) if x == y => x,
            (Shape::Null, x) | (x, Shape::Null) if x.scalar() => x,
            _ => Shape::Unknown,
        }
    }
}

impl Slots for Catalog {
    fn shape(&self, slot: SlotId) -> Shape {
        self.slots[slot as usize].shape
    }

    fn compact_order(&mut self, width: usize, entries: Vec<(usize, M)>, ranks: Arc<[(usize, M)]>) {
        self.emit(Order {
            width,
            entries,
            ranks,
        });
    }

    fn clears(&self, slot: SlotId, key: &str) -> bool {
        matches!(&self.slots[slot as usize].source, Source::Patched(keys) if keys.iter().any(|k| k.as_ref() == key))
    }

    fn merge_rows(&mut self, a: Node, b: Node, parts: [M; 3], present: M, level: Level) -> SlotId {
        let out = self.slot(Shape::Dyn);
        let deletions: Vec<_> = b.deletions(self).cloned().collect();
        if !deletions.is_empty() {
            self.slots[out as usize].source = Source::Patched(deletions.into());
        }
        self.emit(Merge {
            a,
            b,
            parts,
            present,
            level,
            out,
        });
        out
    }

    fn equal(&mut self, a: Node, b: Node, rows: M, nulls: Vec<[Ref; 2]>, out: M) {
        self.emit(Equal {
            a,
            b,
            rows,
            nulls,
            out,
        });
    }

    fn select(&mut self, a: Ref, b: Ref, take: M, _present: M) -> SlotId {
        let out = self.slot(self.picked(a, b));
        self.emit(Select { a, b, take, out });
        out
    }

    fn settle(&mut self, a: Ref, b: Ref, take: M, rows: M) -> SlotId {
        let out = self.slot(self.picked(a, b));
        self.emit(Settle {
            item_patch: false,
            a,
            b,
            take,
            rows,
            out,
        });
        out
    }
}

impl<'g> Builder<'g> {
    fn slot(&mut self, shape: Shape) -> SlotId {
        self.catalog.slot(shape)
    }

    fn input(&mut self, layout: &Layout) -> Result<Node, Refusal> {
        let input = self.input_view(layout)?;
        if !self.nested.shared_writes {
            let branches = self.graph.graph.edge_count() >= self.graph.graph.node_count()
                || matches!(&self.graph.root.end, End::Finish(ends) if ends.len() > 1);
            if branches
                || self
                    .graph
                    .steps
                    .iter()
                    .flatten()
                    .any(|s| matches!(s.node.kind, DecisionNodeKind::FunctionNode { .. }))
            {
                self.catalog.detach_inputs();
            }
            // A fork or an opaque callee can observe the same object twice.
            // Independent calls can bind their argument before constructing
            // a receiver. Keep the field tree through the linear prefix.
            let retain = branches
                || (input
                    .fields
                    .iter()
                    .any(|(_, child)| !child.fields.is_empty())
                    && Subgraphs::wanted(self.graph)
                    && !self.nested.independent);
            return Ok(if retain { self.nested(&input) } else { input });
        }
        // The graph owns nested containers for the duration of this run.
        // Typed fields already build one fresh object per row. Only opaque
        // columns may contain containers borrowed from the caller.
        self.catalog.detach_inputs();
        Ok(self.nested(&input))
    }

    fn input_view(&mut self, layout: &Layout) -> Result<Node, Refusal> {
        if let [(path, shape)] = layout.columns.as_slice() {
            if path.is_empty() {
                self.catalog.slots.push(SlotInfo {
                    shape: *shape,
                    source: Source::Input(0),
                });
                let slot = (self.catalog.slots.len() - 1) as SlotId;
                let present = self.masks.validity(slot);
                return Ok(Node {
                    identity: Default::default(),
                    leaf: Some(Ref { slot, present }),
                    obj: None,
                    fields: Vec::new(),
                    order: None,
                });
            }
        }
        let mut root = Node::root(M::All);
        for (index, (path, shape)) in layout.columns.iter().enumerate() {
            self.catalog.slots.push(SlotInfo {
                shape: *shape,
                source: Source::Input(index),
            });
            let slot = (self.catalog.slots.len() - 1) as SlotId;
            let present = self.masks.validity(slot);
            root.insert(path, Ref { slot, present }, M::All)?;
        }
        let mut fields = std::mem::take(&mut root.fields);
        for (_, child) in fields.iter_mut() {
            child.objects_from_leaves(&mut self.masks);
        }
        root.fields = fields;
        if !layout.order.is_empty() {
            for order in &layout.order {
                let mut node = &mut root;
                for &index in &order.path {
                    node = &mut node.fields.get_mut(index).ok_or(Refusal::Layout)?.1;
                }
                if order.fields.iter().any(|&index| index >= node.fields.len()) {
                    return Err(Refusal::Layout);
                }
                node.order = Some(
                    order
                        .fields
                        .iter()
                        .map(|&field| {
                            let mask = self.masks.produced();
                            self.masks.input_order.push(mask);
                            (field, mask)
                        })
                        .collect(),
                );
            }
        } else if root
            .fields
            .iter()
            .any(|(_, child)| !child.fields.is_empty())
        {
            root.input_order(&mut self.masks);
        }
        Ok(root)
    }

    fn read(&mut self, view: &Node, key: &str, base: Option<&str>) -> Read {
        if let Some(rest) = key.strip_prefix("$nodes.") {
            return self.node_read(rest);
        }
        if key.starts_with('$') {
            return Read::Row;
        }
        match base {
            Some(base) => match base.strip_prefix("$nodes.") {
                Some(rest) => self.node_read(&format!("{rest}.{key}")),
                None if base.starts_with('$') => Read::Row,
                None => self.resolved(view, &format!("{base}.{key}")),
            },
            None => self.resolved(view, key),
        }
    }

    fn locate(&self, rest: &str, whole: bool) -> Placed {
        let (name, path) = rest.split_once('.').unwrap_or((rest, ""));
        if !crate::ZEN_CONFIG
            .nodes_in_context
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Placed::Missing;
        }
        let found = self
            .views
            .iter()
            .rev()
            .find(|(n, _)| {
                self.graph
                    .step_at(*n)
                    .is_some_and(|s| s.node.name.as_ref() == name)
            })
            .map(|(_, v)| v.clone());
        let Some(found) = found else {
            return Placed::Missing;
        };
        let named = self
            .graph
            .steps
            .iter()
            .flatten()
            .filter(|s| s.node.name.as_ref() == name)
            .count();
        if named > 1 || (path.is_empty() && !whole) || path.split('.').any(|s| s == "$nodes") {
            return Placed::Row;
        }
        Placed::Found(found, path.to_string())
    }

    fn node_read(&mut self, rest: &str) -> Read {
        match self.locate(rest, false) {
            Placed::Missing => Read::Absent,
            Placed::Row => Read::Row,
            Placed::Found(view, path) => self.resolved(&view, &path),
        }
    }

    fn resolved(&mut self, view: &Node, key: &str) -> Read {
        match view.resolve(key, &self.catalog) {
            Err(_) => Read::Row,
            Ok(Resolved::Leaf(leaf)) => Read::Column(leaf),
            Ok(Resolved::Absent) => Read::Absent,
            Ok(Resolved::Object(node)) => Read::Column(self.column(&node)),
            Ok(Resolved::Extract(from, path)) => {
                let out = self.slot(Shape::Dyn);
                self.catalog.emit(Extract { from, path, out });
                let present = self.masks.valued(out);
                Read::Column(Ref { slot: out, present })
            }
        }
    }

    fn null(&mut self) -> Ref {
        let slot = match self
            .null
            .filter(|slot| (*slot as usize) < self.catalog.slots.len())
        {
            Some(slot) => slot,
            None => {
                let slot = self.slot(Shape::Null);
                self.catalog.emit(Null { out: slot });
                self.null = Some(slot);
                slot
            }
        };
        Ref {
            slot,
            present: M::All,
        }
    }

    fn value(&mut self, view: &Node, path: &str) -> Ref {
        if let Some(rest) = path.strip_prefix("$nodes.") {
            return match self.locate(rest, true) {
                Placed::Found(found, at) if at.is_empty() => self.whole(&found),
                Placed::Found(found, at) => self.value(&found, &at),
                Placed::Missing | Placed::Row => self.null(),
            };
        }
        match view.resolve(path, &self.catalog) {
            Ok(Resolved::Leaf(leaf)) => leaf,
            Ok(Resolved::Absent) => self.null(),
            Ok(Resolved::Object(node)) => self.whole(&node),
            Ok(Resolved::Extract(from, path)) => self.extract(from, path),
            Err(_) => {
                let from = self.whole(view);
                self.extract(from, path.split('.').map(Arc::from).collect())
            }
        }
    }

    fn extract(&mut self, from: Ref, path: Vec<Arc<str>>) -> Ref {
        let out = self.slot(Shape::Dyn);
        self.catalog.emit(Extract { from, path, out });
        Ref {
            slot: out,
            present: M::All,
        }
    }

    fn origin(&mut self, origin: Origin) -> Ref {
        match origin {
            Origin::Value(value) | Origin::List(value) => value,
            Origin::View(view, None) => self.whole(view),
            Origin::View(view, Some(base)) => self.value(view, base),
        }
    }

    fn scoped(&mut self, node: NodeIndex, origin: Origin) -> Box<Scoped> {
        let input = self.origin(origin);
        let nodes = match origin {
            Origin::List(_) => None,
            _ => self.graph.step_at(node).and_then(|step| self.nodes(step)),
        };
        Box::new(Scoped { input, nodes })
    }

    fn lane(
        &mut self,
        node: NodeIndex,
        kind: Program,
        program: &LaneProgram,
        origin: Origin,
        outs: Vec<SlotId>,
    ) -> LaneOp {
        let p = program.program();
        let mut reads: Vec<(Arc<str>, Ref)> = Vec::new();
        let mut bound = Vec::with_capacity(p.read_sites().len());
        for key in p.read_sites() {
            let site = match (key, origin, p.writes_env) {
                (None, _, _) | (_, Origin::Value(_) | Origin::List(_), _) | (_, _, true) => {
                    Site::Row
                }
                (Some(key), Origin::View(view, base), false) => {
                    match reads.iter().position(|(k, _)| k.as_ref() == key) {
                        Some(at) => Site::Column(at),
                        None => match self.read(view, key, base) {
                            Read::Row => Site::Row,
                            Read::Absent => Site::Absent,
                            Read::Column(leaf) => {
                                reads.push((Arc::from(key), leaf));
                                Site::Column(reads.len() - 1)
                            }
                        },
                    }
                }
            };
            bound.push(site);
        }
        let scope = (p.writes_env || p.needs_rows(&bound)).then(|| self.scoped(node, origin));
        let stable = p.stable() && !p.opaque() && scope.is_none();
        let uniform = reads.is_empty() && stable;
        LaneOp {
            node,
            program: kind,
            reads,
            bound,
            outs,
            list: None,
            uniform,
            stable,
            specialized: OnceLock::new(),
            own: None,
            scope,
        }
    }

    fn coalesce(
        &mut self,
        input: &Node,
        path: &str,
        fallback: Const,
        target: &str,
    ) -> Option<Node> {
        let value = match fallback {
            Const::Number(n) => Literal::Num(n),
            Const::Bool(b) => Literal::Bool(b),
            Const::String(ref s) => Literal::Str(s.clone()),
            _ => return None,
        };
        let leaf = match input.resolve(path, &self.catalog).ok()? {
            Resolved::Leaf(leaf) => leaf,
            Resolved::Object(mut object)
                if path == target && object.leaf.is_none() && !path.contains('$') =>
            {
                // Coalescing a present object returns that same receiver. A
                // missing object alone takes the scalar alternative.
                let present = self.masks.not(object.obj.unwrap_or(M::None));
                if present != M::None {
                    // Only the missing rows need a scalar. Mask the null
                    // placeholder so its validity cannot shadow the fallback.
                    let from = Ref {
                        slot: self.null().slot,
                        present: M::None,
                    };
                    let out = self.slot(match &value {
                        Literal::Num(_) => Shape::Num,
                        Literal::Bool(_) => Shape::Bool,
                        Literal::Str(_) => Shape::Text,
                        _ => return None,
                    });
                    self.catalog.emit(Coalesce { from, value, out });
                    object.leaf = Some(Ref { slot: out, present });
                }
                return Some(object);
            }
            _ => return None,
        };
        let shape = match (&value, self.catalog.shape(leaf.slot)) {
            (Literal::Num(_), Shape::Num) => Shape::Num,
            (Literal::Str(_), Shape::Text) => Shape::Text,
            (Literal::Bool(_), Shape::Bool) => Shape::Bool,
            _ => return None,
        };
        if !self.masks.implied(leaf) {
            return None;
        }
        let out = self.slot(shape);
        self.catalog.emit(Coalesce {
            from: leaf,
            value,
            out,
        });
        Some(Node::leaf(Ref {
            slot: out,
            present: M::All,
        }))
    }

    fn alias(
        &mut self,
        input: &Node,
        program: &LaneProgram,
        index: usize,
        target: &str,
    ) -> Option<Node> {
        let (path, fallback) = program.output_read(index)?;
        if let Some(value) = fallback {
            return self.coalesce(input, &path, value, target);
        }
        match input.resolve(&path, &self.catalog) {
            Ok(Resolved::Leaf(leaf)) if self.masks.implied(leaf) => Some(Node {
                identity: Default::default(),
                leaf: Some(Ref {
                    slot: leaf.slot,
                    present: M::All,
                }),
                obj: None,
                fields: Vec::new(),
                order: None,
            }),
            Ok(Resolved::Object(mut node)) if node.leaf.is_none() && !path.contains('$') => {
                let obj = node.obj.unwrap_or(M::None);
                if obj != M::All {
                    let null = self.null().slot;
                    let missing = self.masks.not(obj);
                    node.leaf = Some(Ref {
                        slot: null,
                        present: missing,
                    });
                }
                Some(node)
            }
            _ => None,
        }
    }

    fn source<'v>(
        &mut self,
        node: NodeIndex,
        transform: &'v Transform,
        input: &'v Node,
        arrayed: bool,
    ) -> Origin<'v> {
        let whole = match arrayed {
            true => Origin::Value(self.whole(input)),
            false => Origin::View(input, None),
        };
        let viewable = match (&transform.base, arrayed) {
            (Some(base), false) => self.viewable(input, base),
            _ => None,
        };
        match (&transform.input_field, &transform.base, viewable) {
            (None, _, _) => whole,
            (Some(_), Some(base), Some(true)) => Origin::View(input, Some(base)),
            (Some(_), Some(base), Some(false)) => Origin::Value(self.value(input, base)),
            (Some((program, _)), _, _) => Origin::Value(self.field(node, program, whole)),
        }
    }

    fn viewable(&self, input: &Node, base: &str) -> Option<bool> {
        let (view, at) = match base.strip_prefix("$nodes.") {
            Some(rest) => match self.locate(rest, true) {
                Placed::Missing => return Some(true),
                Placed::Row => return None,
                Placed::Found(found, at) => (found, at),
            },
            None if base.starts_with('$') => return None,
            None => return Some(base.is_empty() || input.viewable(base, &self.catalog)),
        };
        Some(at.is_empty() || view.viewable(&at, &self.catalog))
    }

    fn field(&mut self, node: NodeIndex, program: &LaneProgram, origin: Origin) -> Ref {
        let slot = self.slot(Shape::Dyn);
        let op = self.lane(node, Program::Field, program, origin, vec![slot]);
        self.catalog.emit(op);
        Ref {
            slot,
            present: M::All,
        }
    }

    fn expression(
        &mut self,
        node: NodeIndex,
        body: Expression,
        transform: &Transform,
        input: &Node,
        arrayed: bool,
    ) -> Node {
        let Expression {
            program,
            keys,
            empty,
            entries,
            opaque,
        } = body;
        if keys.is_empty()
            && transform.input_field.is_none()
            && transform.output_path.is_none()
            && !transform.looped
        {
            let out = Node::root(M::All);
            self.results.push((node, out.clone()));
            return match transform.pass_through {
                true => Node::merge(
                    input,
                    &out,
                    Level::Patch,
                    &mut self.masks,
                    &mut self.catalog,
                ),
                false => out,
            };
        }
        let p = program.program();
        // Returning a record through a conditional, coalesce or alias must
        // preserve the receiver used by the pass-through merge. Keep scalar
        // reads and unrelated fields in their original columns.
        let mut bound = None;
        if transform.pass_through && input.fields.iter().any(|(_, n)| !n.fields.is_empty()) {
            for path in p.reads() {
                let Ok(Resolved::Object(object)) = input.resolve(path, &self.catalog) else {
                    continue;
                };
                let view = bound.get_or_insert_with(|| input.clone());
                if let Some(field) = view.field_mut(path) {
                    *field = Node::leaf(self.column(&object));
                }
            }
        }
        let input = bound.as_ref().unwrap_or(input);
        let origin = self.source(node, transform, input, arrayed);
        let aliasable =
            matches!(origin, Origin::View(_, None)) && !opaque && !p.has_dynamic_scope();
        let mut aliases: Vec<_> = (0..keys.len())
            .map(|index| {
                if aliasable {
                    self.alias(input, program, index, &keys[index])
                } else {
                    None
                }
            })
            .collect();
        let reduced = if aliases.iter().any(Option::is_some) && aliases.iter().any(Option::is_none)
        {
            let kept: Vec<_> = aliases
                .iter()
                .enumerate()
                .filter_map(|(index, alias)| alias.is_none().then_some(index))
                .collect();
            match program.project_outputs(&kept) {
                Some(program) => Some(Reduced {
                    program,
                    entries: kept
                        .into_iter()
                        .map(|index| entries[index].clone())
                        .collect(),
                }),
                None => {
                    aliases.fill(None);
                    None
                }
            }
        } else {
            None
        };
        let lane_program = reduced.as_ref().map_or(program, |r| &r.program);
        let mut kinds = lane_program.program().output_kinds();
        let mut out = Node::root(M::All);
        let mut outs = Vec::new();
        for (((key, empty), (_, source)), alias) in keys
            .iter()
            .zip(empty.iter())
            .zip(entries.iter())
            .zip(aliases.iter_mut())
        {
            let path = match &transform.output_path {
                Some(prefix) => format!("{prefix}.{key}"),
                None => key.to_string(),
            };
            if let Some(alias) = alias.take() {
                out.put(&path, alias, M::All);
                continue;
            }
            let Some(kind) = kinds.next() else {
                break;
            };
            let shape = match (kind, source.trim() == "null") {
                (_, true) => Shape::Null,
                (LaneKind::Num, _) => Shape::Num,
                (LaneKind::Bool, _) => Shape::Bool,
                (LaneKind::Str, _) => Shape::Text,
                _ => Shape::Dyn,
            };
            let slot = self.slot(shape);
            outs.push(slot);
            let value = match empty {
                true => Node::root(M::All),
                false => Node::leaf(Ref {
                    slot,
                    present: M::All,
                }),
            };
            out.put(&path, value, M::All);
        }
        if let (true, Some(prefix)) = (keys.is_empty(), &transform.output_path) {
            out.put(prefix, Node::root(M::All), M::All);
        }
        drop(kinds);
        if !outs.is_empty() {
            let mut op = self.lane(node, Program::Expression, lane_program, origin, outs);
            op.own = reduced.map(Box::new);
            self.catalog.emit(op);
        }
        self.results.push((node, out.clone()));
        match transform.pass_through {
            true => Node::merge(
                input,
                &out,
                Level::Patch,
                &mut self.masks,
                &mut self.catalog,
            ),
            false => out,
        }
    }

    fn assembled(
        &mut self,
        node: NodeIndex,
        program: &LaneProgram,
        keys: &Arc<[Arc<str>]>,
        transform: &Transform,
        input: &Node,
        arrayed: bool,
    ) -> Node {
        let origin = self.source(node, transform, input, arrayed);
        let mut outs: Vec<SlotId> = keys.iter().map(|_| self.slot(Shape::Dyn)).collect();
        let slot = self.slot(Shape::Dyn);
        outs.push(slot);
        let op = self.lane(node, Program::Expression, program, origin, outs);
        self.catalog.emit(op);
        let leaf = Node {
            identity: Default::default(),
            leaf: Some(Ref {
                slot,
                present: M::All,
            }),
            obj: None,
            fields: Vec::new(),
            order: None,
        };
        let out = match &transform.output_path {
            Some(path) => Node::wrap(leaf, path),
            None => leaf,
        };
        self.results.push((node, out.clone()));
        match transform.pass_through {
            true => Node::merge(
                input,
                &out,
                Level::Patch,
                &mut self.masks,
                &mut self.catalog,
            ),
            false => out,
        }
    }

    fn table(
        &mut self,
        node: NodeIndex,
        table: &Table,
        transform: &Transform,
        input: &Node,
        arrayed: bool,
    ) -> Node {
        let paths = table.output_paths();
        let keys: Vec<&str> = paths.iter().map(|path| path.as_ref()).collect();
        let mode = match (
            table.first_hit(),
            table.collects(),
            table.ordered() || CompiledGraph::overlapping(&keys),
        ) {
            (true, _, false) => TableMode::First,
            (false, true, false) if !self.nested.shared_writes => TableMode::Collected,
            _ => TableMode::Rows,
        };
        let origin = self.source(node, transform, input, arrayed);
        let mut scoped = table.ordered() || matches!(origin, Origin::Value(_) | Origin::List(_));
        let mut reads: Vec<(Arc<str>, Option<Ref>)> = Vec::new();
        for program in table.programs() {
            let p = program.program();
            scoped |= p.has_dynamic_scope();
            for key in p.reads() {
                // Unary cells rebind `$` locally. Before a reference is
                // set it is an ordinary user key, including for deduplication.
                if zen_expression::lane::Term::field_at(key).is_some()
                    || reads.iter().any(|(k, _)| k.as_ref() == key)
                {
                    continue;
                }
                let read = match origin {
                    Origin::View(view, base) => self.read(view, key, base),
                    Origin::Value(_) | Origin::List(_) => Read::Row,
                };
                match read {
                    Read::Column(leaf) => reads.push((Arc::from(key), Some(leaf))),
                    Read::Absent => reads.push((Arc::from(key), None)),
                    Read::Row => scoped = true,
                }
            }
        }
        let scope = scoped.then(|| self.scoped(node, origin));
        let replaced = table.collect_hit() && transform.output_path.is_none();
        let out = match mode {
            TableMode::Rows => {
                let slot = self.slot(Shape::Dyn);
                self.catalog.emit(TableOp {
                    node,
                    reads,
                    outs: vec![slot],
                    present: Vec::new(),
                    matched: M::All,
                    mode,
                    scope,
                });
                // A first-hit miss is a no-op when patching the input. A
                // wrapped miss still writes null at the requested output path.
                let present = if transform.pass_through
                    && transform.output_path.is_none()
                    && !table.collect_hit()
                {
                    self.masks.valued(slot)
                } else {
                    M::All
                };
                let leaf = Node::leaf(Ref { slot, present });
                match &transform.output_path {
                    Some(path) => Node::wrap(leaf, path),
                    None => leaf,
                }
            }
            _ => {
                let mut out = Node::root(M::None);
                let mut outs = Vec::with_capacity(paths.len());
                let mut present = Vec::with_capacity(paths.len());
                for path in paths.iter() {
                    let shape = table.slot_kind(path).map_or(Shape::Unknown, Shape::from);
                    let slot = self.slot(shape);
                    let mask = self.masks.produced();
                    outs.push(slot);
                    present.push(mask);
                    out.put(
                        path,
                        Node::leaf(Ref {
                            slot,
                            present: mask,
                        }),
                        M::None,
                    );
                }
                let matched = self.masks.produced();
                out.objects_from_leaves(&mut self.masks);
                out.obj = Some(matched);
                self.catalog.emit(TableOp {
                    node,
                    reads,
                    outs,
                    present,
                    matched,
                    mode,
                    scope,
                });
                match &transform.output_path {
                    None => out,
                    Some(path) => {
                        let null = self.slot(Shape::Dyn);
                        self.catalog.emit(Null { out: null });
                        let missing = self.masks.not(matched);
                        out.leaf = Some(Ref {
                            slot: null,
                            present: missing,
                        });
                        Node::wrap(out, path)
                    }
                }
            }
        };
        self.results.push((node, out.clone()));
        if !transform.pass_through || replaced {
            return out;
        }
        // A miss returns the input itself. A sibling may subsequently
        // join that same receiver, including its explicit null fields.
        let receiver;
        let input = if out.leaf.is_some() && input.leaf.is_none() {
            receiver = Node::leaf(self.whole(input));
            &receiver
        } else {
            input
        };
        Node::merge(
            input,
            &out,
            Level::Patch,
            &mut self.masks,
            &mut self.catalog,
        )
    }

    fn nested(&mut self, view: &Node) -> Node {
        let fields = view
            .fields
            .iter()
            .map(|(key, child)| {
                let child = match child.fields.is_empty() {
                    true => child.clone(),
                    false => Node {
                        identity: child.identity.clone(),
                        leaf: Some(self.column(child)),
                        obj: None,
                        fields: Vec::new(),
                        order: None,
                    },
                };
                (key.clone(), child)
            })
            .collect();
        Node {
            identity: view.identity.clone(),
            leaf: view.leaf,
            obj: view.obj,
            order: view.order.clone(),
            fields,
        }
    }

    // Materializing a path as a column must preserve its presence. Reading the
    // entire value as an expression instead yields null on missing rows.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn column(&mut self, view: &Node) -> Ref {
        if let Some(leaf) = view.leaf.filter(|leaf| leaf.present == M::All) {
            return leaf;
        }
        // Intern one level at a time. Each nested field already has a
        // column, so the cache key only needs its identity and slot. Keeping
        // the original subtree at every level takes quadratic space.
        let node = self.nested(view);
        if !self.nested.shared_writes {
            if let Some(found) = self.objects.get(&node) {
                return *found;
            }
        }
        let out = self.slot(Shape::Dyn);
        let column = Ref {
            slot: out,
            present: view.presence(&mut self.masks),
        };
        if !self.nested.shared_writes {
            self.objects.insert(node.clone(), column);
        }
        self.catalog.emit(Pack { node, out });
        column
    }

    fn whole(&mut self, view: &Node) -> Ref {
        Ref {
            slot: self.column(view).slot,
            present: M::All,
        }
    }

    fn nodes(&mut self, step: &Step) -> Option<Vec<(Arc<str>, Ref)>> {
        if !step.nodes
            || !crate::ZEN_CONFIG
                .nodes_in_context
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        // A branch inherits the parent views. A node is appended only after
        // its inputs have been planned, so this is exactly the visible prefix.
        let views: Vec<(Arc<str>, Arc<Node>)> = self
            .views
            .iter()
            .filter_map(|(nid, view)| {
                Some((self.graph.step_at(*nid)?.node.name.clone(), view.clone()))
            })
            .collect();
        Some(
            views
                .into_iter()
                .map(|(name, view)| (name, self.whole(&view)))
                .collect(),
        )
    }

    fn child(
        &mut self,
        node: NodeIndex,
        step: &Step,
        content: &DecisionNodeContent,
        input: &Node,
    ) -> Result<Node, Refusal> {
        let subgraphs = self
            .nested
            .subgraphs
            .clone()
            .ok_or(Refusal::Child(ChildRefusal::Unresolved))?;
        if self.nested.stack.contains(&content.key) {
            return Err(Refusal::Child(ChildRefusal::Cycle));
        }
        let child = subgraphs
            .get(&content.key)
            .cloned()
            .ok_or(Refusal::Child(ChildRefusal::Unresolved))?;
        let graph = Call::compiled(&child).map_err(|_| Refusal::Child(ChildRefusal::Unresolved))?;
        let effects = subgraphs.effects(graph);
        if self.nested.shared_writes || effects.shared_writes {
            // The child must see the parent's actual row-owned objects.
            return Err(Refusal::Child(ChildRefusal::Whole));
        }
        if Self::validated(graph, &child) {
            return Err(Refusal::Child(ChildRefusal::Schemas));
        }
        let attributes = &content.transform_attributes;
        // A host node may consult the parent's history. A compiled child
        // with no such reads must not force every preceding view into rows.
        let history = effects.history;
        // A whole input or a history read can retain an object also present
        // in the caller. Plain selectors only require its descendants.
        let receiver;
        let input = if !history && attributes.input_field.as_deref().is_some_and(Self::plain) {
            input
        } else {
            receiver = self.nested(input);
            &receiver
        };
        if matches!(attributes.execution_mode, TransformExecutionMode::Loop) {
            let (list, empty_default) = match attributes.input_field.as_deref() {
                Some(field) if Self::plain(field) => match self.read(input, field, None) {
                    Read::Column(list) => (list, false),
                    _ => return Err(Refusal::Child(ChildRefusal::InputField)),
                },
                // Preserve the receiver for a potentially fallible lookup
                // on a scalar or array, including before a nullish default.
                Some(field) => {
                    let shape = lists::Source::parse(field)
                        .ok_or(Refusal::Child(ChildRefusal::InputField))?;
                    let program = step
                        .decision_selector()
                        .ok_or(Refusal::Child(ChildRefusal::InputField))?;
                    self.list_argument(node, input, shape, program)
                }
                None if input.leaf.is_some() && input.fields.is_empty() => {
                    (input.leaf.unwrap(), false)
                }
                _ => return Err(Refusal::Child(ChildRefusal::InputField)),
            };
            let out = self.slot(Shape::List);
            let nodes = if history { self.nodes(step) } else { None };
            // The selected array can inherit a date proof only while the
            // receiver is immutable. A derived list starts a new boundary.
            let immutable = self.nested.independent;
            let inherited = immutable
                && matches!(
                    self.catalog.slots[list.slot as usize].source,
                    Source::Input(_)
                );
            let objects = if immutable && !history && !attributes.pass_through {
                Subgraphs::object_paths(graph)
            } else {
                Box::default()
            };
            self.catalog.emit(EachChild {
                empty_default,
                inherited,
                objects,
                body: OnceLock::new(),
                stack: self
                    .nested
                    .stack
                    .iter()
                    .cloned()
                    .chain([content.key.clone()])
                    .collect(),
                node,
                list,
                item_context: effects.item_context,
                nodes,
                content: child,
                out,
            });
            let leaf = Node::leaf(Ref {
                slot: out,
                present: M::All,
            });
            let Some(path) = attributes.output_path.as_deref() else {
                return Ok(leaf);
            };
            let output = Node::wrap(leaf, path);
            return Ok(if attributes.pass_through {
                Node::merge(
                    input,
                    &output,
                    Level::Patch,
                    &mut self.masks,
                    &mut self.catalog,
                )
            } else {
                output
            });
        }
        let mut view = match attributes.input_field.as_deref() {
            None => input.clone(),
            Some(field) if Self::plain(field) => match input.resolve(field, &self.catalog)? {
                Resolved::Object(view) => view,
                _ => return Err(Refusal::Child(ChildRefusal::InputField)),
            },
            Some(_) => return Err(Refusal::Child(ChildRefusal::InputField)),
        };
        if !Self::tree(&view, true) {
            return Err(Refusal::Child(ChildRefusal::Whole));
        }
        self.project_columns(&mut view);
        let mut leaves = Vec::new();
        view.leaves(&mut leaves);
        let mut order = Vec::new();
        let mut order_masks = Vec::new();
        Self::bind_order(&view, &mut Vec::new(), &mut order, &mut order_masks);
        let layout = Layout {
            clean: false,
            order,
            columns: leaves
                .iter()
                .map(|(path, r)| {
                    let shape = match self.catalog.shape(r.slot) {
                        shape @ (Shape::Num | Shape::Bool | Shape::Text) => shape,
                        _ => Shape::Dyn,
                    };
                    (path.clone(), shape)
                })
                .collect(),
        };
        let stack: Arc<[Arc<str>]> = self
            .nested
            .stack
            .iter()
            .cloned()
            .chain([content.key.clone()])
            .collect();
        let (layout, bound) = graph.plan().nested(graph, layout, &subgraphs, stack);
        let root = bound
            .as_ref()
            .as_ref()
            .map_err(|refusal| Refusal::ChildPlan(Box::new(refusal.clone())))?
            .clone();
        let mut keys = Vec::new();
        let out = match &root.end {
            SegEnd::Switch { .. } => {
                // The child still runs on columns. Its outgoing shape is
                // unknown until the active branches have finished.
                let out = self.slot(Shape::Dyn);
                let present = self.masks.produced();
                keys.push(ChildKey {
                    path: Arc::from(""),
                    child: None,
                    out,
                    present,
                    empty: false,
                });
                Node::leaf(Ref { slot: out, present })
            }
            SegEnd::Finish(refs) if matches!(refs.as_slice(), [(path, _)] if path.is_empty()) => {
                let (path, r) = &refs[0];
                if attributes.pass_through {
                    return Err(Refusal::Child(ChildRefusal::Whole));
                }
                let slot = self.slot(root.slots[r.slot as usize].shape);
                let present = self.masks.produced();
                keys.push(ChildKey {
                    path: path.clone(),
                    child: Some(*r),
                    out: slot,
                    present,
                    empty: false,
                });
                Node {
                    identity: Default::default(),
                    leaf: Some(Ref { slot, present }),
                    obj: None,
                    fields: Vec::new(),
                    order: None,
                }
            }
            SegEnd::Finish(refs) => {
                let mut out = Node::root(M::All);
                let mut empties = Vec::new();
                for (path, r) in refs {
                    if path.is_empty() {
                        return Err(Refusal::Child(ChildRefusal::Whole));
                    }
                    let slot = self.slot(root.slots[r.slot as usize].shape);
                    let present = self.masks.produced();
                    let empty = root.pool.empty.iter().any(|op| op.out == r.slot);
                    match empty {
                        true => empties.push((path.clone(), present)),
                        false => out.insert(path, Ref { slot, present }, M::None)?,
                    }
                    keys.push(ChildKey {
                        path: path.clone(),
                        child: Some(*r),
                        out: slot,
                        present,
                        empty,
                    });
                }
                out.objects_from_leaves(&mut self.masks);
                for (path, present) in empties {
                    out.mark(&path, present, &mut self.masks)?;
                }
                out.obj = Some(M::All);
                out
            }
        };
        let nodes = if history { self.nodes(step) } else { None };
        // Compare plan bindings, never row values. Equal views include
        // their masks, insertion order and receiver identity.
        let caller = (attributes.input_field.is_some() && view.obj != Some(M::All))
            .then(|| Box::new(input.clone()));
        // A sparse argument can fail at a different path even when both
        // projections refer to the same child slots.
        let repeatable = caller.is_none() && !history && root.repeatable(graph);
        let previous = if repeatable {
            self.catalog.pool.call.iter().position(|other| {
                other.repeatable
                    && Arc::ptr_eq(&other.content, &child)
                    && Arc::ptr_eq(&other.root, &root)
                    && other.view == view
                    && other.order == order_masks
            })
        } else {
            None
        };
        let inherited = self.nested.independent
            && leaves.iter().all(|(_, column)| {
                matches!(
                    self.catalog.slots[column.slot as usize].source,
                    Source::Input(_)
                )
            });
        self.catalog.emit(ChildOp {
            inherited,
            previous,
            repeatable,
            node,
            view,
            caller,
            nodes,
            content: child,
            root,
            layout,
            columns: leaves.into_iter().map(|(_, column)| column).collect(),
            order: order_masks,
            keys,
        });
        let out = match attributes.output_path.as_deref() {
            Some(path) => Node::wrap(out, path),
            None => out,
        };
        match attributes.pass_through {
            true => Ok(Node::merge(
                input,
                &out,
                Level::Patch,
                &mut self.masks,
                &mut self.catalog,
            )),
            false => Ok(out),
        }
    }

    fn validated(graph: &CompiledGraph, content: &Content) -> bool {
        graph
            .steps
            .iter()
            .flatten()
            .any(|step| match &step.node.kind {
                DecisionNodeKind::InputNode { content: input } => {
                    input.schema.is_some()
                        || content
                            .resolved_schemas
                            .as_ref()
                            .is_some_and(|resolved| resolved.contains_key(&step.node.id))
                }
                DecisionNodeKind::OutputNode { .. } => false,
                _ => content
                    .resolved_schemas
                    .as_ref()
                    .is_some_and(|resolved| resolved.contains_key(&step.node.id)),
            })
    }

    fn plain(field: &str) -> bool {
        !field.is_empty()
            && field.split('.').all(|segment| {
                segment
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && segment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
    }

    fn tree(node: &Node, root: bool) -> bool {
        match (node.leaf, root) {
            (Some(_), true) => false,
            (Some(_), false) => node.fields.is_empty(),
            (None, _) => node
                .fields
                .iter()
                .all(|(_, child)| Self::tree(child, false)),
        }
    }

    fn rows(&mut self, node: NodeIndex, step: &Step, input: &Node, refusal: Refusal) -> Node {
        let nodes = self.nodes(step);
        let out = self.slot(Shape::Dyn);
        let view = match step.kind {
            Kind::Host(_) | Kind::Decision(_) => self.nested(input),
            Kind::Output => {
                let mut view = input.clone();
                self.project_columns(&mut view);
                view
            }
            _ => input.clone(),
        };
        let receiver = RowsOp {
            node,
            view,
            nodes,
            out,
            refusal,
        };
        if let Kind::Decision(target) = &step.kind {
            let callee = Subgraphs::bind(self.nested.subgraphs.as_deref(), &target.key);
            self.catalog.emit(Invoke {
                receiver,
                target: target.clone(),
                callee,
            });
        } else {
            self.catalog.emit(receiver);
        }
        Node::leaf(Ref {
            slot: out,
            present: M::All,
        })
    }

    fn attempt<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let (slots, ops, results, masks) = (
            self.catalog.slots.len(),
            self.catalog.ops.len(),
            self.results.len(),
            self.masks.clone(),
        );
        f(self).inspect_err(|_| {
            self.catalog.slots.truncate(slots);
            self.catalog.rewind(ops);
            self.objects
                .retain(|_, column| (column.slot as usize) < slots);
            self.results.truncate(results);
            self.masks = masks;
        })
    }

    fn looped(
        &mut self,
        node: NodeIndex,
        step: &Step,
        transform: &Transform,
        input: &Node,
        arrayed: bool,
    ) -> Node {
        let whole = match arrayed {
            true => Origin::Value(self.whole(input)),
            false => Origin::View(input, None),
        };
        let list = match &transform.input_field {
            None => self.origin(whole),
            Some((program, source)) => {
                if !arrayed && !self.nested.shared_writes && program.path().is_none() {
                    if let Some(shape) = lists::Source::parse(source) {
                        let list = self.list_field(node, input, shape, program, false);
                        return self.emit_loop(node, step, transform, input, list);
                    }
                }
                let read = match (program.path(), arrayed) {
                    (Some(source), false) => self.read(input, source, None),
                    _ => Read::Row,
                };
                match read {
                    Read::Column(list) => list,
                    Read::Absent => self.null(),
                    Read::Row => self.field(node, program, whole),
                }
            }
        };
        self.emit_loop(node, step, transform, input, list)
    }

    fn emit_loop(
        &mut self,
        node: NodeIndex,
        step: &Step,
        transform: &Transform,
        input: &Node,
        list: Ref,
    ) -> Node {
        let nodes = self.nodes(step);
        // A pass-through patch keeps the existing array when the values
        // compare equal. Its identity matters to a subsequent shared write.
        let shape = if self.nested.shared_writes && transform.pass_through {
            Shape::Dyn
        } else {
            Shape::List
        };
        let out = self.slot(shape);
        self.catalog.emit(Map {
            node,
            list,
            out,
            nodes,
        });
        let leaf = Node::leaf(Ref {
            slot: out,
            present: M::All,
        });
        let Some(path) = &transform.output_path else {
            self.results.push((node, leaf.clone()));
            return leaf;
        };
        let output = Node::wrap(leaf, path);
        self.results.push((node, output.clone()));
        if !transform.pass_through {
            return output;
        }
        let start = self.catalog.pool.settle.len();
        let merged = Node::merge(
            input,
            &output,
            Level::Patch,
            &mut self.masks,
            &mut self.catalog,
        );
        // A native pass-through map has already settled equal fields against
        // its input. This holds only for a write back to that very list.
        if !self.nested.shared_writes {
            for check in &mut self.catalog.pool.settle[start..] {
                check.item_patch = check.a == list && check.b.slot == out;
            }
        }
        merged
    }

    fn view(&self, node: NodeIndex) -> Option<Arc<Node>> {
        self.views
            .iter()
            .rev()
            .find(|(n, _)| *n == node)
            .map(|(_, v)| v.clone())
    }

    fn lists(step: &Step, arrayed: bool) -> bool {
        match &step.kind {
            Kind::Input | Kind::Switch { .. } | Kind::Output | Kind::Fail(_) => arrayed,
            Kind::Host(_) | Kind::Decision(_) => true,
            Kind::Node { body, transform } => {
                (arrayed && transform.pass_through)
                    || (transform.output_path.is_none()
                        && (transform.looped
                            || matches!(body, Body::Table(table) if table.collect_hit())))
            }
        }
    }

    fn unreserved(node: &mut Node) {
        node.order = None; // Final output columns only.
        node.fields
            .retain(|(key, _)| !ZEN_RESERVED_PROPERTIES.contains(&key.as_ref()));
        for (_, child) in node.fields.iter_mut() {
            Self::unreserved(child);
        }
    }

    // Split cacheable field indices from the masks bound by this caller.
    fn bind_order(
        node: &Node,
        path: &mut Vec<usize>,
        layout: &mut Vec<FieldOrder>,
        masks: &mut Vec<M>,
    ) {
        if let Some(order) = &node.order {
            layout.push(FieldOrder {
                path: path.clone(),
                fields: order.iter().map(|&(index, _)| index).collect(),
            });
            masks.extend(order.iter().map(|&(_, mask)| mask));
        }
        for (at, (_, child)) in node.fields.iter().enumerate() {
            if !child.fields.is_empty() {
                path.push(at);
                Self::bind_order(child, path, layout, masks);
                path.pop();
            }
        }
    }

    // Child inputs and schema validation use flat columns. Keep the typed
    // descendants unless their presence alone cannot reconstruct the object.
    fn project_columns(&mut self, view: &mut Node) {
        for (_, child) in &mut view.fields {
            if child.empty_objects(&mut self.masks) != M::None {
                *child = Node::leaf(self.column(child));
            } else {
                self.project_columns(child);
            }
        }
    }

    fn empties(&mut self, node: &mut Node, empty: &mut Option<(SlotId, M)>) {
        for (_, child) in &mut node.fields {
            self.empties(child, empty);
        }
        let present = node.empty_objects(&mut self.masks);
        if present == M::None {
            return;
        }
        // One output path gets one column. Combine just the leaf and empty
        // rows here, leaving populated objects in their descendant columns.
        if let Some(leaf) = node.leaf {
            node.leaf = Some(self.column(&Node {
                identity: Default::default(),
                leaf: Some(leaf),
                obj: Some(present),
                fields: Vec::new(),
                order: None,
            }));
            return;
        }
        let (slot, wanted) = match *empty {
            Some((slot, wanted)) => (slot, self.masks.or(wanted, present)),
            None => (self.catalog.slot(Shape::Dyn), present),
        };
        *empty = Some((slot, wanted));
        node.leaf = Some(Ref { slot, present });
    }

    fn join(&mut self, views: &[Arc<Node>], mode: JoinMode) -> Node {
        // A whole receiver carries its own presence. The merge instruction
        // can read it directly, including the scalar-to-empty-object rule
        // on the first edge. Packing it first would duplicate the column.
        let inputs = views
            .iter()
            .map(|view| {
                if view.fields.is_empty() && view.obj.is_none() && !self.nested.shared_writes {
                    if let Some(leaf) = view.leaf {
                        return leaf;
                    }
                }
                self.whole(view)
            })
            .collect();
        let out = self.slot(Shape::Dyn);
        self.catalog.emit(Join { inputs, out, mode });
        Node {
            identity: Default::default(),
            leaf: Some(Ref {
                slot: out,
                present: M::All,
            }),
            obj: None,
            fields: Vec::new(),
            order: None,
        }
    }

    fn data(&mut self, parents: &[NodeIndex]) -> Node {
        let views: Vec<_> = parents.iter().filter_map(|p| self.view(*p)).collect();
        if views.iter().any(|view| view.leaf.is_some()) {
            return self.join(&views, JoinMode::Merge);
        }
        let mut parents = views.iter();
        let mut acc = match parents.next() {
            Some(head) => head.head(),
            None => Node::root(M::All),
        };
        for parent in parents {
            acc = Node::merge(
                &acc,
                parent,
                Level::Join,
                &mut self.masks,
                &mut self.catalog,
            );
        }
        acc
    }

    fn segment(
        mut self,
        segment: Arc<Segment>,
        layout: &Layout,
        budget: BranchBudget,
        diamond: Option<Diamond>,
    ) -> Result<SegPlan, Refusal> {
        // A terminal array can replace the entire result. A later no-op
        // pass-through must then retain the previous object identity, even
        // for null keys. Bind all such branches to one row-owned receiver.
        let mixed = match &segment.end {
            End::Finish(ends) if ends.len() > 1 => ends.iter().any(|&node| {
                self.graph.step_at(node).is_some_and(|step| {
                    matches!(&step.kind, Kind::Node { body: Body::Table(table), transform }
                        if table.collect_hit() && transform.output_path.is_none())
                })
            }),
            _ => false,
        };
        let mut joins = Vec::new();
        for event in segment.events.iter() {
            let step = self.graph.step_at(event.node).ok_or(Refusal::MissingStep)?;
            let data = match (&step.kind, diamond) {
                (Kind::Input, _) if mixed => {
                    let input = self.input(layout)?;
                    Node::leaf(self.whole(&input))
                }
                (Kind::Input, _) => self.input(layout)?,
                (_, Some(d)) if event.parents.len() == 2 => self.exclusive(d)?,
                _ => self.data(&event.parents),
            };
            let arrayed = match step.kind {
                Kind::Input => data.leaf.is_some(),
                _ => event
                    .parents
                    .iter()
                    .any(|parent| self.arrays.contains(parent)),
            };
            let planned = match &step.kind {
                Kind::Input | Kind::Switch { .. } => Ok(data.clone()),
                Kind::Output if !step.schema => Ok(data.clone()),
                Kind::Output => Err(Refusal::Host(Hosted::OutputSchema)),
                Kind::Decision(content) => {
                    // Bind the selector against the original tree. Eagerly
                    // boxing each object here would hide its field slots.
                    self.attempt(|b| b.child(event.node, step, content, &data))
                }
                Kind::Host(external) => Err(Refusal::Host(external.hosted())),
                Kind::Fail(message) => {
                    self.catalog.emit(Fail {
                        node: event.node,
                        message: message.clone(),
                    });
                    Ok(data.clone())
                }
                Kind::Node {
                    body: Body::Invalid(_),
                    transform,
                } => Ok(self.looped(event.node, step, transform, &data, arrayed)),
                Kind::Node { transform, .. } if transform.looped => {
                    Ok(self.looped(event.node, step, transform, &data, arrayed))
                }
                Kind::Node {
                    body: Body::Table(table),
                    transform,
                } => Ok(self.table(event.node, table, transform, &data, arrayed)),
                Kind::Node {
                    body:
                        Body::Expression {
                            program,
                            keys,
                            overlapping: true,
                            ..
                        },
                    transform,
                } => Ok(self.assembled(event.node, program, keys, transform, &data, arrayed)),
                Kind::Node {
                    body:
                        Body::Expression {
                            program,
                            keys,
                            empty,
                            entries,
                            opaque,
                            ..
                        },
                    transform,
                } => {
                    let body = Expression {
                        program,
                        keys,
                        empty,
                        entries,
                        opaque: *opaque,
                    };
                    let domain = diamond.and_then(|d| d.arm(event.node));
                    if let Some(M::Id(mask)) = domain {
                        self.catalog.ops.push(Inst::Enter(mask));
                    }
                    let result = self.expression(event.node, body, transform, &data, arrayed);
                    if let Some(M::Id(mask)) = domain {
                        self.catalog.ops.push(Inst::Leave(mask));
                    }
                    Ok(result)
                }
            };
            let output = match planned {
                Ok(output) => output,
                Err(reason) => {
                    let hosted = self.rows(event.node, step, &data, reason.clone());
                    self.hosted.push(reason);
                    match (&step.kind, data.leaf.is_none()) {
                        (Kind::Output, true) => data.clone(),
                        _ => hosted,
                    }
                }
            };
            // Materialize nested receivers once before a fork. Both branches
            // must see the same objects when they rejoin, even on a miss.
            let shared_branch = self.graph.graph.neighbors(event.node).nth(1).is_some();
            let mut output = if (self.nested.shared_writes || shared_branch)
                && !matches!(step.kind, Kind::Input)
            {
                self.nested(&output)
            } else {
                output
            };
            if shared_branch && output.leaf.is_none() {
                output.fork();
            }
            if output.leaf.is_some() && Self::lists(step, arrayed) {
                self.arrays.push(event.node);
            }
            // Reconstructing joins from separate snapshots loses shared
            // receivers. Keep the plan view for the trace writer.
            if event.parents.windows(2).any(|pair| pair[0] != pair[1])
                && matches!(&step.kind, Kind::Node { transform, .. } if transform.pass_through || data.leaf.is_none())
            {
                joins.push((event.node, data));
            }
            self.views.push((event.node, Arc::new(output)));
        }
        let end = match &segment.end {
            End::Finish(endings) => {
                let views: Vec<_> = endings
                    .iter()
                    .filter_map(|ending| self.view(*ending))
                    .collect();
                // History references can leave the same object under two
                // different paths in the result of an earlier ending.
                let history = views.len() > 1
                    && self
                        .views
                        .iter()
                        .any(|(id, _)| self.graph.step_at(*id).is_some_and(|step| step.nodes));
                let mut acc = match history || views.iter().any(|view| view.leaf.is_some()) {
                    true => self.join(&views, JoinMode::Ending),
                    false => {
                        let mut acc = Node::root(M::All);
                        for view in &views {
                            acc = Node::merge(
                                &acc,
                                view,
                                Level::Join,
                                &mut self.masks,
                                &mut self.catalog,
                            );
                        }
                        acc
                    }
                };
                // A child can hand its context to another child. Strip
                // reserved keys only at the public output boundary, just as
                // for values stored in dynamic columns.
                if layout.clean {
                    Self::unreserved(&mut acc);
                }
                // The empty column path denotes a whole row. A real empty
                // key must stay inside its object, including its siblings.
                if acc.fields.iter().any(|(key, _)| key.is_empty()) {
                    acc = Node::leaf(self.whole(&acc));
                }
                let mut empty = None;
                for (_, child) in acc.fields.iter_mut() {
                    self.empties(child, &mut empty);
                }
                if let Some((out, present)) = empty {
                    self.catalog.emit(Empty { out, present });
                }
                let mut output = Vec::new();
                acc.leaves(&mut output);
                SegEnd::Finish(output)
            }
            End::Switch { node, parents, .. } => {
                let step = self.graph.step_at(*node).ok_or(Refusal::MissingSwitch)?;
                let Kind::Switch { first, conditions } = &step.kind else {
                    return Err(Refusal::NotSwitch);
                };
                let input = self.data(parents);
                let arrayed = parents.iter().any(|parent| self.arrays.contains(parent));
                // A later predicate may read through a nested alias changed
                // by an earlier one. Keep the receiver intact in that case,
                // instead of extracting all its fields before the first test.
                let mut receiver = None;
                let mut tests = Vec::new();
                let mut always = Vec::new();
                for (index, (_, condition)) in conditions.iter().enumerate() {
                    match condition {
                        Condition::Always => {}
                        Condition::Invalid(_) => continue,
                        Condition::Program(program) => {
                            let origin = if arrayed || step.shared_writes {
                                Origin::Value(*receiver.get_or_insert_with(|| self.whole(&input)))
                            } else {
                                Origin::View(&input, None)
                            };
                            let out = self.slot(Shape::Bool);
                            let op = self.lane(
                                *node,
                                Program::Condition(index),
                                program,
                                origin,
                                vec![out],
                            );
                            if !op.uniform || !program.program().timeless() {
                                self.catalog.pool.predicate.push(op);
                                tests.push(index);
                                continue;
                            }
                            let truth = zen_expression::lane::LaneRunner::new().evaluate_one(
                                program,
                                &zen_expression::context::EvaluationContext::default(),
                                &zen_expression::Scope::default(),
                            );
                            if !matches!(truth, Ok(zen_expression::Variable::Bool(true))) {
                                continue;
                            }
                        }
                    }
                    always.push(index);
                    if *first {
                        break;
                    }
                }
                SegEnd::Switch {
                    first: *first,
                    split: if *first && conditions.len() == 2 {
                        let take = self.masks.produced();
                        [take, self.masks.not(take)]
                    } else {
                        [M::None; 2]
                    },
                    ids: conditions.iter().map(|(id, _)| id.clone()).collect(),
                    tests,
                    always,
                    children: Children::new(budget),
                }
            }
        };
        let mut plan = SegPlan {
            diamond,
            order: Vec::new(),
            pool: self.catalog.pool,
            plain: Code::default(),
            optimized: None,
            segment,
            slots: self.catalog.slots,
            masks: self.masks.finish(),
            end,
            hosted: self.hosted,
            views: self.views,
            joins,
            arrays: self.arrays,
            results: self.results,
            nested: self.nested,
        };
        plan.link(self.graph, self.catalog.ops);
        Ok(plan)
    }
}

impl SegPlan {
    // Only a complete deterministic plan is eligible. Decisions are
    // checked bottom-up. An opaque operation anywhere breaks the proof.
    fn repeatable(&self, graph: &CompiledGraph) -> bool {
        if self.nested.shared_writes
            || !self.hosted.is_empty()
            || self
                .plain
                .instructions()
                .iter()
                .any(|op| matches!(op, Inst::Enter(_)))
            || !matches!(self.end, SegEnd::Finish(_))
        {
            return false;
        }
        let pool = &self.pool;
        if !pool.lookup.is_empty()
            || !pool.fail.is_empty()
            || !pool.map.is_empty()
            || !pool.map_call.is_empty()
            || !pool.host.is_empty()
            || !pool.invoke.is_empty()
            || pool.call.iter().any(|child| !child.repeatable)
        {
            return false;
        }
        pool.compute.iter().all(|lane| {
            if !lane.stable || lane.own.is_some() {
                return false;
            }
            let Some(step) = graph.step_at(lane.node) else {
                return false;
            };
            let Kind::Node {
                body: Body::Expression { program, .. },
                transform,
            } = &step.kind
            else {
                return false;
            };
            let pure = |p: &LaneProgram| {
                p.program().timeless() && !p.program().writes_env && !p.program().shared_writes
            };
            pure(program) && transform.input_field.as_ref().is_none_or(|(p, _)| pure(p))
        })
    }

    fn collect(&self, hosted: &mut Vec<Refusal>) -> Result<(), Refusal> {
        hosted.extend(self.hosted.iter().cloned());
        if let SegEnd::Switch { children, .. } = &self.end {
            let complete = children.each(|child| {
                child
                    .as_ref()
                    .as_ref()
                    .map_err(Refusal::clone)?
                    .collect(hosted)
            })?;
            if !complete {
                return Err(Refusal::IncompleteHistory);
            }
        }
        Ok(())
    }

    pub fn child(&self, graph: &CompiledGraph, layout: &Layout, key: &[u64]) -> Bound {
        let SegEnd::Switch { children, ids, .. } = &self.end else {
            return Arc::new(Err(Refusal::NotSwitch));
        };
        children.get(key, |budget| {
            let outcome = ids
                .iter()
                .enumerate()
                .filter(|(index, _)| {
                    key.get(index / 64)
                        .is_some_and(|word| word >> (index % 64) & 1 == 1)
                })
                .map(|(_, id)| id.clone())
                .collect();
            self.branch(graph, layout, outcome, budget, None)
        })
    }

    fn branch(
        &self,
        graph: &CompiledGraph,
        layout: &Layout,
        outcome: Outcome,
        budget: BranchBudget,
        diamond: Option<Diamond>,
    ) -> Bound {
        let segment = graph.child(&self.segment, outcome);
        let builder = Builder {
            graph,
            masks: self.masks.clone(),
            catalog: Catalog {
                slots: self.slots.clone(),
                ..Catalog::default()
            },
            // Share immutable input views across branches. Trace capture
            // reads only the results of events executed in this segment.
            views: self.views.clone(),
            arrays: self.arrays.clone(),
            results: Vec::new(),
            objects: Default::default(),
            hosted: Vec::new(),
            null: None,
            nested: self.nested.clone(),
        };
        Arc::new(
            builder
                .segment(segment, layout, budget, diamond)
                .map(|mut plan| {
                    plan.order.clone_from(&self.order);
                    plan.order.extend(diamond.filter(|d| d.published));
                    Arc::new(plan)
                }),
        )
    }
}

impl Plan {
    pub fn analyze(graph: &CompiledGraph) -> Plan {
        Plan {
            diamonds: OnceLock::new(),
            shared_writes: graph
                .steps
                .iter()
                .flatten()
                .any(|slot| slot.shared_writes()),
            roots: RwLock::new(Vec::new()),
        }
    }

    pub fn verdict(&self, graph: &CompiledGraph, columns: &Columns) -> Result<(), Refusal> {
        let (_, root) = self
            .root(graph, columns, None, &[], true)
            .ok_or(Refusal::Layout)?;
        let plan = root.as_ref().as_ref().map_err(Refusal::clone)?;
        let mut hosted = Vec::new();
        plan.collect(&mut hosted)?;
        hosted.sort();
        hosted.dedup();
        match hosted.is_empty() {
            true => Ok(()),
            false => Err(Refusal::Mixed(hosted)),
        }
    }

    fn tag(column: &zen_expression::lane::Column) -> Shape {
        match column.values {
            Values::Dec(_) | Values::Scaled { .. } | Values::I64(_) | Values::F64(_) => Shape::Num,
            Values::Bool { .. } => Shape::Bool,
            Values::Utf8 { .. }
            | Values::Text { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => Shape::Text,
            Values::Dict { values, .. } => match values {
                Dictionary::Scaled { .. } => Shape::Num,
                Dictionary::Bool { .. } => Shape::Bool,
                Dictionary::Text { .. } => Shape::Text,
                _ => Shape::Dyn,
            },
            Values::List { .. } | Values::Struct { .. } | Values::Any(_) | Values::Date(_) => {
                Shape::Dyn
            }
            Values::Decimal128(_) | Values::Float64(_) => Shape::Num,
            Values::Temporal(_) => Shape::Text,
        }
    }

    fn shape(index: usize, column: &zen_expression::lane::Column, dated: &[usize]) -> Shape {
        match dated.contains(&index) {
            true => Shape::Dyn,
            false => Self::tag(column),
        }
    }

    fn layout(columns: &Columns, dated: &[usize], clean: bool) -> Option<Layout> {
        let whole = columns.iter().any(|(path, _)| path.is_empty());
        if whole && columns.len() > 1 {
            return None;
        }
        Some(Layout {
            clean,
            order: Vec::new(),
            columns: columns
                .iter()
                .enumerate()
                .map(|(index, (path, column))| {
                    (Arc::from(*path), Self::shape(index, column, dated))
                })
                .collect(),
        })
    }

    fn matches(layout: &Layout, columns: &Columns, dated: &[usize]) -> bool {
        layout.columns.len() == columns.len()
            && layout.columns.iter().zip(columns.iter()).enumerate().all(
                |(index, ((path, tag), (name, column)))| {
                    path.as_ref() == *name && *tag == Self::shape(index, column, dated)
                },
            )
    }

    pub fn root(
        &self,
        graph: &CompiledGraph,
        columns: &Columns,
        subgraphs: Option<&Arc<Subgraphs>>,
        dated: &[usize],
        clean: bool,
    ) -> Option<(Arc<Layout>, Bound)> {
        let closure = subgraphs.map(|subgraphs| subgraphs.closure(graph));
        if let Ok(cache) = self.roots.read() {
            if let Some(root) = cache.iter().find(|root| {
                !root.nested
                    && subgraphs.is_none_or(|s| s.complete())
                    && root.layout.clean == clean
                    && Self::matches(&root.layout, columns, dated)
                    && closure
                        .as_ref()
                        .is_none_or(|closure| Subgraphs::same(closure, &root.closure))
            }) {
                return Some((root.layout.clone(), root.bound.clone()));
            }
        }
        let layout = Arc::new(Self::layout(columns, dated, clean)?);
        let nested = Nested {
            independent: false,
            shared_writes: false,
            subgraphs: subgraphs.cloned(),
            stack: Arc::from([]),
        };
        let bound = self.build(graph, layout.clone(), closure.unwrap_or_default(), nested);
        Some((layout, bound))
    }

    fn nested(
        &self,
        graph: &CompiledGraph,
        layout: Layout,
        subgraphs: &Arc<Subgraphs>,
        stack: Arc<[Arc<str>]>,
    ) -> (Arc<Layout>, Bound) {
        let closure = subgraphs.closure(graph);
        if let Ok(cache) = self.roots.read() {
            if let Some(root) = cache.iter().find(|root| {
                root.nested
                    && subgraphs.complete()
                    && *root.layout == layout
                    && Subgraphs::same(&closure, &root.closure)
            }) {
                return (root.layout.clone(), root.bound.clone());
            }
        }
        let layout = Arc::new(layout);
        let nested = Nested {
            independent: false,
            shared_writes: false,
            subgraphs: Some(subgraphs.clone()),
            stack,
        };
        let bound = self.build(graph, layout.clone(), closure, nested);
        (layout, bound)
    }

    fn build(
        &self,
        graph: &CompiledGraph,
        layout: Arc<Layout>,
        closure: Closure,
        mut nested: Nested,
    ) -> Bound {
        // An unresolved target belongs to this invocation, and recursive
        // definitions must never hold their own code alive via the cache.
        let cacheable = nested
            .subgraphs
            .as_ref()
            .map_or_else(|| !Subgraphs::wanted(graph), |s| s.complete())
            && !closure
                .iter()
                .any(|(_, c)| Call::compiled(c).is_ok_and(|g| std::ptr::eq(g, graph)));
        nested.subgraphs = nested.subgraphs.as_ref().map(|s| s.scoped(&closure));
        nested.shared_writes = self.shared_writes
            || closure.iter().any(|(_, child)| {
                Call::compiled(child).is_ok_and(|graph| graph.plan().shared_writes)
            });
        nested.independent = nested.subgraphs.is_some()
            && Subgraphs::independent(graph, nested.subgraphs.as_deref());
        let builder = Builder {
            graph,
            masks: Masks::default(),
            catalog: Catalog::default(),
            views: Vec::new(),
            arrays: Vec::new(),
            results: Vec::new(),
            objects: Default::default(),
            hosted: Vec::new(),
            null: None,
            nested,
        };
        crate::compiled::switches::SWITCHES.planned_once();
        let nested = !builder.nested.stack.is_empty();
        let bound: Bound = Arc::new(
            builder
                .segment(graph.root.clone(), &layout, Default::default(), None)
                .map(Arc::new),
        );
        if crate::compiled::census::Census::on() {
            if let Ok(plan) = bound.as_ref() {
                let bytes = std::mem::size_of::<SegPlan>()
                    + plan.slots.capacity() * std::mem::size_of::<SlotInfo>()
                    + plan.pool.bytes()
                    + std::mem::size_of_val(plan.plain.instructions())
                    + plan
                        .optimized
                        .as_ref()
                        .map_or(0, |(code, _)| std::mem::size_of_val(code.instructions()))
                    + std::mem::size_of_val(&*plan.segment.events)
                    + plan
                        .segment
                        .events
                        .iter()
                        .map(|e| std::mem::size_of_val(&*e.parents))
                        .sum::<usize>();
                crate::compiled::census::Census::movement(
                    "root plan buffers",
                    plan.plain.instructions().len(),
                    bytes,
                );
            }
        }
        if !cacheable {
            return bound;
        }
        if let Ok(mut cache) = self.roots.write() {
            cache.retain(|root| root.layout != layout || root.nested != nested);
            if cache.len() >= 16 {
                cache.remove(0);
            }
            cache.push(Root {
                layout,
                bound: bound.clone(),
                closure,
                nested,
            });
        }
        bound
    }
}
