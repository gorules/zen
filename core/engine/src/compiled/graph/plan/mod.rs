mod run;
pub(crate) use run::{Parents, PlanOutcome};
pub(crate) mod refusal;
pub(crate) mod subgraphs;
mod view;

use crate::compiled::content::Content;
use crate::compiled::core::segments::Children;
use crate::compiled::graph::call::Call;
use crate::compiled::graph::schedule::{End, Outcome, Segment};
use crate::compiled::graph::{Body, CompiledGraph, Condition, External, Kind, Step, Transform};
use crate::compiled::leaf::Literal;
use crate::compiled::pinning::Located;
use crate::compiled::table::Table;
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use crate::model::DecisionNodeKind;
use petgraph::prelude::NodeIndex;
use refusal::{ChildRefusal, Hosted, Refusal};
use std::sync::{Arc, OnceLock, RwLock};
use subgraphs::{Closure, Subgraphs};
use view::{Level, Masks, Node, Ref, Resolved, Shape, SlotId, Slots, M};
use zen_expression::lane::{
    Binding as Site, Columns, Dictionary, Kind as LaneKind, LaneProgram, Values,
};
use zen_types::decision::{DecisionNodeContent, TransformExecutionMode};

type Bound = Arc<Result<Arc<SegPlan>, Refusal>>;
struct Kept {
    entry: (Arc<str>, Arc<str>),
    fragment: Arc<str>,
}

struct Expression<'s> {
    program: &'s LaneProgram,
    keys: &'s [Arc<str>],
    empty: &'s [bool],
    entries: &'s [(Arc<str>, Arc<str>)],
    fragments: &'s [Arc<str>],
    opaque: bool,
}

pub(crate) struct Plan {
    roots: RwLock<Vec<Root>>,
}

struct Root {
    layout: Arc<Layout>,
    bound: Bound,
    closure: Closure,
    nested: bool,
}

#[derive(PartialEq, Eq, Clone)]
pub(crate) struct Layout(Vec<(Arc<str>, Shape)>);

#[derive(Clone)]
pub(crate) enum Source {
    Input(usize),
    Op,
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
    pub uniform: bool,
    pub stable: bool,
    pub specialized: OnceLock<Option<LaneProgram>>,
    pub own: Option<Box<Reduced>>,
    pub sources: Vec<(Arc<str>, Arc<str>)>,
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
}

enum Read {
    Column(Ref),
    Absent,
    Row,
}

enum Placed {
    Missing,
    Found(Node, String),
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

pub(crate) enum Op {
    Lane(Box<LaneOp>),
    Table(TableOp),
    Select {
        a: Ref,
        b: Ref,
        take: M,
        out: SlotId,
    },
    Settle {
        a: Ref,
        b: Ref,
        take: M,
        rows: M,
        out: SlotId,
    },
    Materialize {
        node: Node,
        out: SlotId,
    },
    Extract {
        from: Ref,
        path: Vec<Arc<str>>,
        out: SlotId,
    },
    Null {
        out: SlotId,
    },
    Empty {
        out: SlotId,
        present: M,
        bare: bool,
        marker: bool,
    },
    Coalesce {
        from: Ref,
        value: Literal,
        out: SlotId,
    },
    MergeRows {
        a: Node,
        b: Node,
        parts: [M; 3],
        present: M,
        level: Level,
        out: SlotId,
    },
    Equal {
        a: Node,
        b: Node,
        rows: M,
        nulls: Vec<[Ref; 2]>,
        out: M,
    },
    Rows(Box<RowsOp>),
    Join {
        inputs: Vec<Ref>,
        out: SlotId,
        mode: JoinMode,
    },
    Loop {
        node: NodeIndex,
        list: Ref,
        out: SlotId,
        nodes: Option<Vec<(Arc<str>, Ref)>>,
    },
    Fail {
        node: NodeIndex,
        message: Arc<str>,
    },
    Assemble {
        keys: Arc<[Arc<str>]>,
        from: Vec<SlotId>,
        out: SlotId,
    },
    Child(Box<ChildOp>),
}

pub(crate) struct ChildKey {
    pub path: Arc<str>,
    pub child: Ref,
    pub out: SlotId,
    pub present: M,
    pub empty: bool,
}

pub(crate) struct ChildOp {
    pub node: NodeIndex,
    pub input: Node,
    pub view: Node,
    pub nodes: Option<Vec<(Arc<str>, Ref)>>,
    pub content: Arc<Content>,
    pub root: Arc<SegPlan>,
    pub layout: Arc<Layout>,
    pub keys: Vec<ChildKey>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinMode {
    Merge,
    Ending,
}

pub(crate) struct RowsOp {
    pub node: NodeIndex,
    pub view: Node,
    pub nodes: Option<Vec<(Arc<str>, Ref)>>,
    pub out: SlotId,
    pub refusal: Refusal,
}

pub(crate) enum Cond {
    Always,
    Never,
    Lane(Box<LaneOp>),
}

pub(crate) enum SegEnd {
    Finish(Vec<(Arc<str>, Ref)>),
    Switch {
        first: bool,
        ids: Vec<Arc<str>>,
        conditions: Vec<Cond>,
        children: Children<Vec<u64>, Bound>,
    },
}

pub(crate) struct SegPlan {
    pub segment: Arc<Segment>,
    pub slots: Vec<SlotInfo>,
    pub masks: Masks,
    pub ops: Vec<Op>,
    pub end: SegEnd,
    pub hosted: Vec<Refusal>,
    views: Vec<(NodeIndex, Node)>,
    arrays: Vec<NodeIndex>,
    results: Vec<(NodeIndex, Node)>,
    nested: Nested,
}

#[derive(Clone, Default)]
struct Nested {
    subgraphs: Option<Arc<Subgraphs>>,
    stack: Arc<[Arc<str>]>,
}

struct Builder<'g> {
    graph: &'g CompiledGraph,
    visible: Box<[NodeIndex]>,
    masks: Masks,
    catalog: Catalog,
    views: Vec<(NodeIndex, Node)>,
    arrays: Vec<NodeIndex>,
    results: Vec<(NodeIndex, Node)>,
    objects: Vec<(Node, Ref)>,
    hosted: Vec<Refusal>,
    null: Option<SlotId>,
    nested: Nested,
}

#[derive(Default)]
struct Catalog {
    slots: Vec<SlotInfo>,
    ops: Vec<Op>,
}

impl Catalog {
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

    fn merge_rows(&mut self, a: Node, b: Node, parts: [M; 3], present: M, level: Level) -> SlotId {
        let out = self.slot(Shape::Dyn);
        self.ops.push(Op::MergeRows {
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
        self.ops.push(Op::Equal {
            a,
            b,
            rows,
            nulls,
            out,
        });
    }

    fn select(&mut self, a: Ref, b: Ref, take: M, _present: M) -> SlotId {
        let out = self.slot(self.picked(a, b));
        self.ops.push(Op::Select { a, b, take, out });
        out
    }

    fn settle(&mut self, a: Ref, b: Ref, take: M, rows: M) -> SlotId {
        let out = self.slot(self.picked(a, b));
        self.ops.push(Op::Settle {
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
        if let [(path, shape)] = layout.0.as_slice() {
            if path.is_empty() {
                self.catalog.slots.push(SlotInfo {
                    shape: *shape,
                    source: Source::Input(0),
                });
                let slot = (self.catalog.slots.len() - 1) as SlotId;
                let present = self.masks.validity(slot);
                return Ok(Node {
                    leaf: Some(Ref { slot, present }),
                    obj: None,
                    fields: Vec::new(),
                });
            }
        }
        let mut root = Node::root(M::All);
        for (index, (path, shape)) in layout.0.iter().enumerate() {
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
            Ok(Resolved::Object(node)) => {
                let slot = self.whole(&node).slot;
                Read::Column(Ref {
                    slot,
                    present: node.obj.unwrap_or(M::None),
                })
            }
            Ok(Resolved::Extract(from, path)) => {
                let out = self.slot(Shape::Dyn);
                self.catalog.ops.push(Op::Extract { from, path, out });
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
                self.catalog.ops.push(Op::Null { out: slot });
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
        self.catalog.ops.push(Op::Extract { from, path, out });
        Ref {
            slot: out,
            present: M::All,
        }
    }

    fn origin(&mut self, origin: Origin) -> Ref {
        match origin {
            Origin::Value(value) => value,
            Origin::View(view, None) => self.whole(view),
            Origin::View(view, Some(base)) => self.value(view, base),
        }
    }

    fn scoped(&mut self, node: NodeIndex, origin: Origin) -> Box<Scoped> {
        let input = self.origin(origin);
        let visible = self.visible.clone();
        let nodes = self
            .graph
            .step_at(node)
            .and_then(|step| self.nodes(step, &visible));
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
        let mut bound = Vec::with_capacity(p.site_keys.len());
        for key in &p.site_keys {
            let site = match (key.as_deref(), origin, p.writes_env) {
                (None, _, _) | (_, Origin::Value(_), _) | (_, _, true) => Site::Row,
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
            uniform,
            stable,
            specialized: OnceLock::new(),
            own: None,
            sources: Vec::new(),
            scope,
        }
    }

    fn literal(text: &str) -> Option<Literal> {
        let text = text.trim();
        match text {
            "true" => return Some(Literal::Bool(true)),
            "false" => return Some(Literal::Bool(false)),
            _ => {}
        }
        let quoted = ['\'', '"']
            .iter()
            .find_map(|q| text.strip_prefix(*q).and_then(|t| t.strip_suffix(*q)))
            .filter(|inner| !inner.contains(['\\', '\'', '"', '$', '`']));
        match quoted {
            Some(inner) => Some(Literal::Str(Arc::from(inner))),
            None if text.chars().all(|c| c.is_ascii_digit() || c == '.')
                && text.starts_with(|c: char| c.is_ascii_digit()) =>
            {
                text.parse::<rust_decimal::Decimal>().ok().map(Literal::Num)
            }
            None => None,
        }
    }

    fn coalesce(&mut self, input: &Node, source: &str) -> Option<Node> {
        let (left, right) = source.split_once("??")?;
        let (Some(value), true) = (Self::literal(right), Self::path(left.trim())) else {
            return None;
        };
        let Ok(Resolved::Leaf(leaf)) = input.resolve(left.trim(), &self.catalog) else {
            return None;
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
        self.catalog.ops.push(Op::Coalesce {
            from: leaf,
            value,
            out,
        });
        Some(Node::leaf(Ref {
            slot: out,
            present: M::All,
        }))
    }

    fn path(path: &str) -> bool {
        !matches!(path, "" | "true" | "false" | "null")
            && path.split('.').all(|segment| {
                segment
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && segment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
    }

    fn alias(&mut self, input: &Node, source: &str) -> Option<Node> {
        let path = source.trim();
        if !Self::path(path) {
            return self.coalesce(input, path);
        }
        match input.resolve(path, &self.catalog) {
            Ok(Resolved::Leaf(leaf)) if self.masks.implied(leaf) => Some(Node {
                leaf: Some(Ref {
                    slot: leaf.slot,
                    present: M::All,
                }),
                obj: None,
                fields: Vec::new(),
            }),
            Ok(Resolved::Object(mut node)) if node.leaf.is_none() && !source.contains('$') => {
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
            None => (input.clone(), base.to_string()),
        };
        Some(at.is_empty() || view.viewable(&at, &self.catalog))
    }

    fn field(&mut self, node: NodeIndex, program: &LaneProgram, origin: Origin) -> Ref {
        let slot = self.slot(Shape::Dyn);
        let op = self.lane(node, Program::Field, program, origin, vec![slot]);
        self.catalog.ops.push(Op::Lane(Box::new(op)));
        Ref {
            slot,
            present: M::All,
        }
    }

    fn expression(
        &mut self,
        node: NodeIndex,
        step: &Step,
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
            fragments,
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
        let origin = self.source(node, transform, input, arrayed);
        let aliasable = matches!(origin, Origin::View(_, None))
            && !opaque
            && !p.opaque()
            && !p.writes_env
            && !p.chain;
        let mut aliases: Vec<Option<Node>> = Vec::with_capacity(keys.len());
        for (key, fragment) in keys.iter().zip(fragments.iter()) {
            let root = format!("$.{}", key.split('.').next().unwrap_or_default());
            let read = entries.iter().any(|(_, v)| v.contains(root.as_str()));
            aliases.push(match aliasable && !read && fragments.len() == keys.len() {
                true => self.alias(input, fragment),
                false => None,
            });
        }
        let kept: Vec<Kept> = match aliases.iter().any(Option::is_some) {
            true => entries
                .iter()
                .zip(fragments.iter())
                .zip(&aliases)
                .filter(|(_, alias)| alias.is_none())
                .map(|((entry, fragment), _)| Kept {
                    entry: entry.clone(),
                    fragment: fragment.clone(),
                })
                .collect(),
            false => Vec::new(),
        };
        let reduced = match kept.is_empty() {
            false => {
                let refs: Vec<(&str, &str)> = kept
                    .iter()
                    .map(|kept| (kept.entry.0.as_ref(), kept.fragment.as_ref()))
                    .collect();
                let labels: Vec<u64> = kept
                    .iter()
                    .map(|kept| Located::expression(&step.node.id, &kept.entry.0))
                    .collect();
                match LaneProgram::compile_many_located(&refs, true, &labels) {
                    Ok(program) => Some(Reduced {
                        program,
                        entries: kept.into_iter().map(|kept| kept.entry).collect(),
                    }),
                    Err(_) => {
                        aliases.iter_mut().for_each(|alias| *alias = None);
                        None
                    }
                }
            }
            true => None,
        };
        let lane_program = reduced.as_ref().map_or(program, |r| &r.program);
        let lp = lane_program.program();
        let loose = lp.loose();
        let lane_regs: Vec<_> = match lp.outputs.is_empty() {
            true => vec![lp.out],
            false => lp.outputs.clone(),
        };
        let mut lane_regs = lane_regs.into_iter();
        let mut out = Node::root(M::All);
        let mut outs = Vec::new();
        let mut sources = Vec::new();
        for ((((key, empty), (_, source)), alias), fragment) in keys
            .iter()
            .zip(empty.iter())
            .zip(entries.iter())
            .zip(aliases.iter_mut())
            .zip(fragments.iter())
        {
            let path = match &transform.output_path {
                Some(prefix) => format!("{prefix}.{key}"),
                None => key.to_string(),
            };
            if let Some(alias) = alias.take() {
                out.put(&path, alias, M::All);
                continue;
            }
            let Some(reg) = lane_regs.next() else {
                break;
            };
            let shape = match (lp.kinds[reg as usize], source.trim() == "null") {
                (_, true) => Shape::Null,
                _ if loose[reg as usize] => Shape::Dyn,
                (LaneKind::Num, _) => Shape::Num,
                (LaneKind::Bool, _) => Shape::Bool,
                (LaneKind::Str, _) => Shape::Text,
                _ => Shape::Dyn,
            };
            let slot = self.slot(shape);
            outs.push(slot);
            sources.push((key.clone(), fragment.clone()));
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
        if !outs.is_empty() {
            let mut op = self.lane(node, Program::Expression, lane_program, origin, outs);
            op.own = reduced.map(Box::new);
            op.sources = sources;
            self.catalog.ops.push(Op::Lane(Box::new(op)));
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
        let from: Vec<SlotId> = keys.iter().map(|_| self.slot(Shape::Dyn)).collect();
        let op = self.lane(node, Program::Expression, program, origin, from.clone());
        self.catalog.ops.push(Op::Lane(Box::new(op)));
        let slot = self.slot(Shape::Dyn);
        self.catalog.ops.push(Op::Assemble {
            keys: keys.clone(),
            from,
            out: slot,
        });
        let leaf = Node {
            leaf: Some(Ref {
                slot,
                present: M::All,
            }),
            obj: None,
            fields: Vec::new(),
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
            CompiledGraph::overlapping(&keys),
        ) {
            (true, _, false) => TableMode::First,
            (false, true, false) => TableMode::Collected,
            _ => TableMode::Rows,
        };
        let origin = self.source(node, transform, input, arrayed);
        let mut scoped = matches!(origin, Origin::Value(_));
        let mut reads: Vec<(Arc<str>, Option<Ref>)> = Vec::new();
        for program in table.programs() {
            let p = program.program();
            scoped |= p.opaque() || p.writes_env || p.chain;
            for key in p.site_keys.iter() {
                let Some(key) = key.as_deref() else {
                    continue;
                };
                if key == "$"
                    || zen_expression::lane::Term::field_at(key).is_some()
                    || reads.iter().any(|(k, _)| k.as_ref() == key)
                {
                    continue;
                }
                let read = match origin {
                    Origin::View(view, base) => self.read(view, key, base),
                    Origin::Value(_) => Read::Row,
                };
                match read {
                    Read::Column(leaf) => reads.push((Arc::from(key), Some(leaf))),
                    Read::Absent => reads.push((Arc::from(key), None)),
                    Read::Row => scoped = true,
                }
            }
        }
        let scope = scoped.then(|| self.scoped(node, origin));
        let replaced = !table.first_hit() && !table.collects() && transform.output_path.is_none();
        let out = match mode {
            TableMode::Rows => {
                let slot = self.slot(Shape::Dyn);
                self.catalog.ops.push(Op::Table(TableOp {
                    node,
                    reads,
                    outs: vec![slot],
                    present: Vec::new(),
                    matched: M::All,
                    mode,
                    scope,
                }));
                let leaf = Node::leaf(Ref {
                    slot,
                    present: M::All,
                });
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
                self.catalog.ops.push(Op::Table(TableOp {
                    node,
                    reads,
                    outs,
                    present,
                    matched,
                    mode,
                    scope,
                }));
                match &transform.output_path {
                    None => out,
                    Some(path) => {
                        let null = self.slot(Shape::Dyn);
                        self.catalog.ops.push(Op::Null { out: null });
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
        match transform.pass_through && !replaced {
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

    fn nested(&mut self, view: &Node) -> Node {
        let fields = view
            .fields
            .iter()
            .map(|(key, child)| {
                let child = match child.fields.is_empty() {
                    true => child.clone(),
                    false => {
                        let leaf = child.leaf.map_or(M::None, |leaf| leaf.present);
                        let present = self.masks.or(leaf, child.obj.unwrap_or(M::None));
                        let slot = self.whole(child).slot;
                        Node {
                            leaf: Some(Ref { slot, present }),
                            obj: None,
                            fields: Vec::new(),
                        }
                    }
                };
                (key.clone(), child)
            })
            .collect();
        Node {
            leaf: view.leaf,
            obj: view.obj,
            fields,
        }
    }

    fn whole(&mut self, view: &Node) -> Ref {
        if let Some(leaf) = view.leaf.filter(|leaf| leaf.present == M::All) {
            return leaf;
        }
        if let Some((_, found)) = self.objects.iter().find(|(n, _)| n == view) {
            return Ref {
                slot: found.slot,
                present: M::All,
            };
        }
        let node = self.nested(view);
        let out = self.slot(Shape::Dyn);
        self.catalog.ops.push(Op::Materialize { node, out });
        self.objects.push((
            view.clone(),
            Ref {
                slot: out,
                present: view.obj.unwrap_or(M::None),
            },
        ));
        Ref {
            slot: out,
            present: M::All,
        }
    }

    fn nodes(&mut self, step: &Step, visible: &[NodeIndex]) -> Option<Vec<(Arc<str>, Ref)>> {
        if !step.nodes
            || !crate::ZEN_CONFIG
                .nodes_in_context
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let views: Vec<(Arc<str>, Node)> = visible
            .iter()
            .filter_map(|nid| {
                Some((
                    self.graph.step_at(*nid)?.node.name.clone(),
                    self.view(*nid)?,
                ))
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
        visible: &[NodeIndex],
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
        if Self::validated(graph, &child) {
            return Err(Refusal::Child(ChildRefusal::Schemas));
        }
        let attributes = &content.transform_attributes;
        if !matches!(attributes.execution_mode, TransformExecutionMode::Single) {
            return Err(Refusal::Child(ChildRefusal::Loop));
        }
        let view = match attributes.input_field.as_deref() {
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
        let mut leaves = Vec::new();
        view.leaves("", &mut leaves);
        let layout = Layout(
            leaves
                .iter()
                .map(|(path, r)| {
                    let shape = match self.catalog.shape(r.slot) {
                        shape @ (Shape::Num | Shape::Bool | Shape::Text) => shape,
                        _ => Shape::Dyn,
                    };
                    (path.clone(), shape)
                })
                .collect(),
        );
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
        let SegEnd::Finish(refs) = &root.end else {
            return Err(Refusal::Child(ChildRefusal::Branches));
        };
        let mut keys = Vec::with_capacity(refs.len());
        let out = match refs.as_slice() {
            [(path, r)] if path.is_empty() => {
                if attributes.pass_through {
                    return Err(Refusal::Child(ChildRefusal::Whole));
                }
                let slot = self.slot(root.slots[r.slot as usize].shape);
                let present = self.masks.produced();
                keys.push(ChildKey {
                    path: path.clone(),
                    child: *r,
                    out: slot,
                    present,
                    empty: false,
                });
                Node {
                    leaf: Some(Ref { slot, present }),
                    obj: None,
                    fields: Vec::new(),
                }
            }
            refs => {
                let mut out = Node::root(M::All);
                let mut empties = Vec::new();
                for (path, r) in refs {
                    if path.is_empty() {
                        return Err(Refusal::Child(ChildRefusal::Whole));
                    }
                    let slot = self.slot(root.slots[r.slot as usize].shape);
                    let present = self.masks.produced();
                    let empty = root
                        .ops
                        .iter()
                        .any(|op| matches!(op, Op::Empty { out, .. } if *out == r.slot));
                    match empty {
                        true => empties.push((path.clone(), present)),
                        false => out.insert(path, Ref { slot, present }, M::None)?,
                    }
                    keys.push(ChildKey {
                        path: path.clone(),
                        child: *r,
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
        let nodes = self.nodes(step, visible);
        self.catalog.ops.push(Op::Child(Box::new(ChildOp {
            node,
            input: input.clone(),
            view,
            nodes,
            content: child,
            root,
            layout,
            keys,
        })));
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

    fn rows(
        &mut self,
        node: NodeIndex,
        step: &Step,
        input: &Node,
        visible: &[NodeIndex],
        refusal: Refusal,
    ) -> Node {
        let nodes = self.nodes(step, visible);
        let out = self.slot(Shape::Dyn);
        let view = match step.kind {
            Kind::Host(_) => self.nested(input),
            _ => input.clone(),
        };
        self.catalog.ops.push(Op::Rows(Box::new(RowsOp {
            node,
            view,
            nodes,
            out,
            refusal,
        })));
        Node::leaf(Ref {
            slot: out,
            present: M::All,
        })
    }

    fn attempt<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let (slots, ops, objects, results, masks) = (
            self.catalog.slots.len(),
            self.catalog.ops.len(),
            self.objects.len(),
            self.results.len(),
            self.masks.clone(),
        );
        f(self).inspect_err(|_| {
            self.catalog.slots.truncate(slots);
            self.catalog.ops.truncate(ops);
            self.objects.truncate(objects);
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
            Some((program, _)) => {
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
        let visible = self.visible.clone();
        let nodes = self.nodes(step, &visible);
        let out = self.slot(Shape::List);
        self.catalog.ops.push(Op::Loop {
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
        match transform.pass_through {
            true => Node::merge(
                input,
                &output,
                Level::Patch,
                &mut self.masks,
                &mut self.catalog,
            ),
            false => output,
        }
    }

    fn view(&self, node: NodeIndex) -> Option<Node> {
        self.views
            .iter()
            .rev()
            .find(|(n, _)| *n == node)
            .map(|(_, v)| v.clone())
    }

    fn lists(step: &Step, arrayed: bool) -> bool {
        match &step.kind {
            Kind::Input | Kind::Switch { .. } | Kind::Output | Kind::Fail(_) => arrayed,
            Kind::Host(_) => true,
            Kind::Node { body, transform } => {
                (arrayed && transform.pass_through)
                    || (transform.output_path.is_none()
                        && (transform.looped
                            || matches!(body, Body::Table(table) if table.collect_hit())))
            }
        }
    }

    fn unreserved(node: &mut Node) {
        node.fields
            .retain(|(key, _)| !ZEN_RESERVED_PROPERTIES.contains(&key.as_ref()));
        for (_, child) in node.fields.iter_mut() {
            Self::unreserved(child);
        }
    }

    fn empties(&mut self, node: &mut Node, empty: &mut Option<(SlotId, M)>) {
        for (_, child) in node.fields.iter_mut() {
            self.empties(child, empty);
        }
        let obj = node.obj.unwrap_or(M::None);
        if obj == M::None {
            return;
        }
        let null = match node.leaf {
            None => None,
            Some(leaf) if self.nested.stack.is_empty() && self.nulls(leaf.slot) => {
                Some(leaf.present)
            }
            Some(_) => return,
        };
        let mut taken = null.unwrap_or(M::None);
        for (_, child) in &node.fields {
            let leaf = child.leaf.map_or(M::None, |l| l.present);
            taken = self.masks.or(taken, leaf);
            taken = self.masks.or(taken, child.obj.unwrap_or(M::None));
        }
        let present = self.masks.and_not(obj, taken);
        if present == M::None {
            return;
        }
        if let Some(null) = null {
            let slot = self.catalog.slot(Shape::Dyn);
            self.catalog.ops.push(Op::Empty {
                out: slot,
                present,
                bare: false,
                marker: false,
            });
            node.leaf = Some(Ref {
                slot,
                present: self.masks.or(null, present),
            });
            return;
        }
        let (slot, wanted) = match *empty {
            Some((slot, wanted)) => (slot, self.masks.or(wanted, present)),
            None => (self.catalog.slot(Shape::Dyn), present),
        };
        *empty = Some((slot, wanted));
        node.leaf = Some(Ref { slot, present });
    }

    fn nulls(&self, slot: SlotId) -> bool {
        self.catalog
            .ops
            .iter()
            .any(|op| matches!(op, Op::Null { out } if *out == slot))
    }

    fn join(&mut self, views: &[Node], mode: JoinMode) -> Node {
        let inputs = views.iter().map(|view| self.whole(view)).collect();
        let out = self.slot(Shape::Dyn);
        self.catalog.ops.push(Op::Join { inputs, out, mode });
        Node {
            leaf: Some(Ref {
                slot: out,
                present: M::All,
            }),
            obj: None,
            fields: Vec::new(),
        }
    }

    fn data(&mut self, parents: &[NodeIndex]) -> Node {
        let views: Vec<Node> = parents.iter().filter_map(|p| self.view(*p)).collect();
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

    fn segment(mut self, segment: Arc<Segment>, layout: &Layout) -> Result<SegPlan, Refusal> {
        for event in segment.events.iter() {
            let step = self.graph.step_at(event.node).ok_or(Refusal::MissingStep)?;
            self.visible = event.visible.clone();
            let data = match step.kind {
                Kind::Input => self.input(layout)?,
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
                Kind::Host(External::Decision(content)) if self.nested.subgraphs.is_some() => {
                    self.attempt(|b| b.child(event.node, step, content, &data, &event.visible))
                }
                Kind::Host(external) => Err(Refusal::Host(external.hosted())),
                Kind::Fail(message) => {
                    self.catalog.ops.push(Op::Fail {
                        node: event.node,
                        message: message.clone(),
                    });
                    Ok(data.clone())
                }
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
                            fragments,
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
                        fragments,
                        opaque: *opaque,
                    };
                    Ok(self.expression(event.node, step, body, transform, &data, arrayed))
                }
            };
            let output = match planned {
                Ok(output) => output,
                Err(reason) => {
                    let hosted = self.rows(event.node, step, &data, &event.visible, reason.clone());
                    self.hosted.push(reason);
                    match (&step.kind, data.leaf.is_none()) {
                        (Kind::Output, true) => data.clone(),
                        _ => hosted,
                    }
                }
            };
            if output.leaf.is_some() && Self::lists(step, arrayed) {
                self.arrays.push(event.node);
            }
            self.views.push((event.node, output));
        }
        let end = match &segment.end {
            End::Finish(endings) => {
                let views: Vec<Node> = endings
                    .iter()
                    .filter_map(|ending| self.view(*ending))
                    .collect();
                let mut acc = match views.iter().any(|view| view.leaf.is_some()) {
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
                Self::unreserved(&mut acc);
                let mut empty = None;
                for (_, child) in acc.fields.iter_mut() {
                    self.empties(child, &mut empty);
                }
                if let Some((out, present)) = empty {
                    self.catalog.ops.push(Op::Empty {
                        out,
                        present,
                        bare: true,
                        marker: !self.nested.stack.is_empty(),
                    });
                }
                let mut output = Vec::new();
                acc.leaves("", &mut output);
                SegEnd::Finish(output)
            }
            End::Switch {
                node,
                parents,
                visible,
                ..
            } => {
                let step = self.graph.step_at(*node).ok_or(Refusal::MissingSwitch)?;
                let Kind::Switch { first, conditions } = &step.kind else {
                    return Err(Refusal::NotSwitch);
                };
                self.visible = visible.clone();
                let input = self.data(parents);
                let arrayed = parents.iter().any(|parent| self.arrays.contains(parent));
                let mut built = Vec::with_capacity(conditions.len());
                for (index, (_, condition)) in conditions.iter().enumerate() {
                    built.push(match condition {
                        Condition::Always => Cond::Always,
                        Condition::Invalid(_) => Cond::Never,
                        Condition::Program(program) => {
                            let origin = match arrayed {
                                true => Origin::Value(self.whole(&input)),
                                false => Origin::View(&input, None),
                            };
                            let out = self.slot(Shape::Bool);
                            let op = self.lane(
                                *node,
                                Program::Condition(index),
                                program,
                                origin,
                                vec![out],
                            );
                            match op.uniform && program.program().timeless() {
                                true => {
                                    let scope = zen_expression::Scope::default();
                                    let truth = zen_expression::lane::LaneRunner::new()
                                        .evaluate_one(
                                            program,
                                            &zen_expression::context::EvaluationContext::default(),
                                            &scope,
                                        );
                                    match truth {
                                        Ok(zen_expression::Variable::Bool(true)) => Cond::Always,
                                        _ => Cond::Never,
                                    }
                                }
                                false => Cond::Lane(Box::new(op)),
                            }
                        }
                    });
                }
                SegEnd::Switch {
                    first: *first,
                    ids: conditions.iter().map(|(id, _)| id.clone()).collect(),
                    conditions: built,
                    children: Children::new(),
                }
            }
        };
        Ok(SegPlan {
            segment,
            slots: self.catalog.slots,
            masks: self.masks,
            ops: self.catalog.ops,
            end,
            hosted: self.hosted,
            views: self.views,
            arrays: self.arrays,
            results: self.results,
            nested: self.nested,
        })
    }
}

impl SegPlan {
    fn collect(&self, hosted: &mut Vec<Refusal>) -> Result<(), Refusal> {
        hosted.extend(self.hosted.iter().cloned());
        if let SegEnd::Switch { children, .. } = &self.end {
            children.each(|child| {
                child
                    .as_ref()
                    .as_ref()
                    .map_err(Refusal::clone)?
                    .collect(hosted)
            })?;
        }
        Ok(())
    }

    pub fn child(&self, graph: &CompiledGraph, layout: &Layout, key: &[u64]) -> Bound {
        let SegEnd::Switch { children, ids, .. } = &self.end else {
            return Arc::new(Err(Refusal::NotSwitch));
        };
        children.get(key, || self.branch(graph, layout, ids, key))
    }

    fn branch(
        &self,
        graph: &CompiledGraph,
        layout: &Layout,
        ids: &[Arc<str>],
        key: &[u64],
    ) -> Bound {
        let outcome: Outcome = ids
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                key.get(index / 64)
                    .is_some_and(|word| word >> (index % 64) & 1 == 1)
            })
            .map(|(_, id)| id.clone())
            .collect();
        let segment = graph.child(&self.segment, outcome);
        let builder = Builder {
            graph,
            visible: Box::default(),
            masks: self.masks.clone(),
            catalog: Catalog {
                slots: self.slots.clone(),
                ops: Vec::new(),
            },
            views: self.views.clone(),
            arrays: self.arrays.clone(),
            results: self.results.clone(),
            objects: Vec::new(),
            hosted: Vec::new(),
            null: None,
            nested: self.nested.clone(),
        };
        Arc::new(builder.segment(segment, layout).map(Arc::new))
    }
}

impl Plan {
    pub fn analyze(_graph: &CompiledGraph) -> Plan {
        Plan {
            roots: RwLock::new(Vec::new()),
        }
    }

    pub fn verdict(&self, graph: &CompiledGraph, columns: &Columns) -> Result<(), Refusal> {
        let (_, root) = self
            .root(graph, columns, None, &[])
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

    fn layout(columns: &Columns, dated: &[usize]) -> Option<Layout> {
        let whole = columns.iter().any(|(path, _)| path.is_empty());
        if whole && columns.len() > 1 {
            return None;
        }
        Some(Layout(
            columns
                .iter()
                .enumerate()
                .map(|(index, (path, column))| {
                    (Arc::from(*path), Self::shape(index, column, dated))
                })
                .collect(),
        ))
    }

    fn matches(layout: &Layout, columns: &Columns, dated: &[usize]) -> bool {
        layout.0.len() == columns.len()
            && layout.0.iter().zip(columns.iter()).enumerate().all(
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
    ) -> Option<(Arc<Layout>, Bound)> {
        let closure = subgraphs.map(|subgraphs| subgraphs.closure(graph));
        if let Ok(cache) = self.roots.read() {
            if let Some(root) = cache.iter().find(|root| {
                !root.nested
                    && Self::matches(&root.layout, columns, dated)
                    && closure
                        .as_ref()
                        .is_none_or(|closure| Subgraphs::same(closure, &root.closure))
            }) {
                return Some((root.layout.clone(), root.bound.clone()));
            }
        }
        let layout = Arc::new(Self::layout(columns, dated)?);
        let nested = Nested {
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
                root.nested && *root.layout == layout && Subgraphs::same(&closure, &root.closure)
            }) {
                return (root.layout.clone(), root.bound.clone());
            }
        }
        let layout = Arc::new(layout);
        let nested = Nested {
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
        nested: Nested,
    ) -> Bound {
        let builder = Builder {
            graph,
            visible: Box::default(),
            masks: Masks::default(),
            catalog: Catalog::default(),
            views: Vec::new(),
            arrays: Vec::new(),
            results: Vec::new(),
            objects: Vec::new(),
            hosted: Vec::new(),
            null: None,
            nested,
        };
        crate::compiled::switches::SWITCHES.planned_once();
        let nested = !builder.nested.stack.is_empty();
        let bound: Bound = Arc::new(builder.segment(graph.root.clone(), &layout).map(Arc::new));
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
