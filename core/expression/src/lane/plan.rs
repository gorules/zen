//! Lane's owned, child-first expression plan. Resolve lexical bindings,
//! effects and draw positions before choosing instructions for any layout.
//! Ids refer to this plan only. Projection can share the whole arena.
mod bindings;
mod embed;
use super::compile::LaneCompiler;
use super::effect::{Effect, Literal};
use super::program::RootBinding;
use super::{Const, Hints, Kind, Program, Term};
use crate::compiler::CompilerError;
use crate::functions::{DateMethod, FunctionKind, InternalFunction, MethodKind};
use crate::intellisense::type_provider::TypesProvider;
use crate::lexer::{ArithmeticOperator, Bracket, ComparisonOperator, LogicalOperator, Operator};
use crate::parser::Node;
use crate::variable::VariableType;
pub(super) use bindings::Link;
use rust_decimal::Decimal;
use std::sync::Arc;

// A field at the root must not acquire the meaning of a Lane local,
// a positional argument, a dotted path or a list-element type hint.
pub(super) fn record_key(key: &str) -> bool {
    zen_types::path::DotPath::plain(key) && !key.starts_with(['$', '#']) && !key.contains("[]")
}

/// Conservative source properties, independent of runtime column types.
/// A guarded expression can have effects that no row actually executes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Effects(u16);

impl Effects {
    const READ: u16 = 1;
    const ROOT: u16 = 1 << 1;
    const DOLLAR: u16 = 1 << 2;
    const BUILT: u16 = 1 << 3;
    const WRITE: u16 = 1 << 4;
    const CLOCK: u16 = 1 << 5;
    const DRAW: u16 = 1 << 6;
    const GUARDED: u16 = 1 << 7;
    const FAULT: u16 = 1 << 8;
    const NO_FOLD: u16 = 1 << 9;
    const DYNAMIC_DOLLAR: u16 = 1 << 10;
    // Discharged by a direct static field access. Keep ROOT even then:
    // standalone scopes, history, snapshots and alias analysis still
    // distinguish a root read from a lexical name.
    const ROOT_SCOPE: u16 = 1 << 11;
    // An explicit graph write owns its snapshot even if it is relocated
    // into another region. This bit lives on the output, never on a load.
    const SNAPSHOT: u16 = 1 << 12;
    // A supplied dollar may have written a member observed by this output.
    const PRIOR_MEMBER: u16 = 1 << 13;
    // Shape still observes earlier writes, but does not expose their values.
    const ROOT_KEYS: u16 = 1 << 14;

    pub fn reads_environment(self) -> bool {
        self.0 & Self::READ != 0
    }

    pub fn reads_root(self) -> bool {
        self.0 & Self::ROOT != 0
    }

    pub fn reads_root_scope(self) -> bool {
        self.0 & (Self::ROOT_SCOPE | Self::ROOT_KEYS) != 0
    }

    fn needs_root_value(self) -> bool {
        self.0 & Self::ROOT_SCOPE != 0
    }

    pub(super) fn root_keys(self) -> bool {
        self.0 & Self::ROOT_KEYS != 0
    }

    pub fn reads_dollar(self) -> bool {
        self.0 & Self::DOLLAR != 0
    }

    pub fn assigns(self) -> bool {
        self.0 & Self::WRITE != 0
    }

    pub fn uses_clock(self) -> bool {
        self.0 & Self::CLOCK != 0
    }

    pub fn draws(self) -> bool {
        self.0 & Self::DRAW != 0
    }

    pub fn conditional(self) -> bool {
        self.0 & Self::GUARDED != 0
    }

    /// Includes fallible operations in branches and nested closures, even
    /// when a particular layout can use an infallible fast path.
    pub fn may_fail(self) -> bool {
        self.0 & Self::FAULT != 0
    }

    fn dynamic_dollar(self) -> bool {
        self.0 & Self::DYNAMIC_DOLLAR != 0
    }

    pub(super) fn snapshot(self, exports: Exports) -> bool {
        self.0 & Self::SNAPSHOT != 0
            || matches!(
                exports,
                Exports::Snapshots | Exports::DynamicDollar | Exports::Object
            ) && self.0 & (Self::ROOT | Self::BUILT) != 0
    }

    pub(super) fn foldable(self) -> bool {
        self.0 & (Self::READ | Self::WRITE | Self::DRAW | Self::NO_FOLD) == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Id {
    slot: u32,
    pub effects: Effects,
    pub kind: Option<Kind>,
    pub element: Option<Kind>,
}

type Pairs = Box<[(Id, Id)]>;

#[derive(Debug, PartialEq, Clone)]
pub(super) enum Expr {
    Null,
    Bool(bool),
    Number(Decimal),
    String(Arc<str>),
    Identifier(Arc<str>),
    // Explicit external wires stay external across relocation unless
    // explicitly rebound. Preserve the bare Env vs member Path distinction.
    External(Arc<str>),
    Qualified(Arc<[Arc<str>]>),
    Pointer(u32),
    Root,
    TemplateString(Box<[Id]>),
    Array(Box<[Id]>),
    Object(Pairs),
    Assignments {
        list: Pairs,
        output: Option<Id>,
    },
    Closure(Id),
    Parenthesized(Id),
    // Detach a selected value without affecting the other choice arms.
    Snapshot(Id),
    Member {
        node: Id,
        property: Id,
    },
    Slice {
        node: Id,
        from: Option<Id>,
        to: Option<Id>,
    },
    Interval {
        left: Id,
        right: Id,
        left_bracket: Bracket,
        right_bracket: Bracket,
    },
    Conditional {
        condition: Id,
        on_true: Id,
        on_false: Id,
    },
    Unary {
        node: Id,
        operator: Operator,
    },
    Binary {
        left: Id,
        right: Id,
        operator: Operator,
    },
    FunctionCall {
        kind: FunctionKind,
        arguments: Box<[Id]>,
        draw: u32,
    },
    MethodCall {
        kind: MethodKind,
        this: Id,
        arguments: Box<[Id]>,
    },
    Error,
}

#[derive(Default, Debug)]
pub(super) struct Tree {
    nodes: Vec<Expr>,
    links: Vec<(u32, Link)>,
    // Sparse diagnostic labels for expressions within an isolated stage.
    sites: Vec<(u32, u32)>,
    // Output projection here is physical. Even a dead stage must execute
    // in source order, since it can raise a row-local fault.
    pub(super) exports: Option<Box<[u32]>>,
    pub(super) retire: Vec<Vec<usize>>,
    pub(super) observe_prefix: bool,
}

impl std::ops::Index<Id> for Tree {
    type Output = Expr;
    fn index(&self, id: Id) -> &Expr {
        &self.nodes[id.slot as usize]
    }
}

impl Tree {
    pub fn number(&self, mut id: Id) -> Option<Decimal> {
        let mut negative = false;
        loop {
            id = match self[id] {
                Expr::Number(n) => return Some(if negative { -n } else { n }),
                Expr::Parenthesized(inner) => inner,
                Expr::Unary {
                    node,
                    operator: Operator::Arithmetic(ArithmeticOperator::Subtract),
                } => {
                    negative = !negative;
                    node
                }
                Expr::Unary {
                    node,
                    operator: Operator::Arithmetic(ArithmeticOperator::Add),
                } => node,
                _ => return None,
            }
        }
    }

    pub fn literal(&self, id: Id) -> Option<Const> {
        match &self[id] {
            Expr::Null => Some(Const::Null),
            Expr::Bool(v) => Some(Const::Bool(*v)),
            Expr::String(v) => Some(Const::String(v.clone())),
            _ => self.number(id).map(Const::Number),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn constant(&self, id: Id) -> Option<Const> {
        match &self[id] {
            Expr::Array(items) => items
                .iter()
                .map(|&i| self.constant(i))
                .collect::<Option<_>>()
                .map(Const::Array),
            _ => self.literal(id),
        }
    }
}

#[derive(Default)]
struct Capture<'a> {
    tree: Tree,
    types: Option<&'a TypesProvider>,
    aliases: Vec<Option<&'a str>>,
    effects: Effects,
    next_draw: u32,
    shared: Option<Box<Sharing<'a>>>,
}

#[derive(Default)]
struct Sharing<'a> {
    nodes: ahash::HashMap<(*const Node<'a>, usize), Id>,
    draws: ahash::HashMap<*const Node<'a>, u32>,
    scope: usize,
    next_scope: usize,
}

impl<'a> Capture<'a> {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn type_kind(t: &VariableType) -> Option<Kind> {
        match t {
            VariableType::Number => Some(Kind::Num),
            VariableType::Bool => Some(Kind::Bool),
            VariableType::String | VariableType::Const(_) | VariableType::Enum(..) => {
                Some(Kind::Str)
            }
            VariableType::Nullable(inner) => Self::type_kind(inner),
            _ => None,
        }
    }

    fn list(&mut self, items: &[&'a Node<'a>]) -> Box<[Id]> {
        items.iter().map(|n| self.save(n)).collect()
    }

    fn pairs(&mut self, items: &[(&'a Node<'a>, &'a Node<'a>)]) -> Pairs {
        items
            .iter()
            .map(|(k, v)| (self.save(k), self.save(v)))
            .collect()
    }

    fn scoped(&mut self, body: &'a Node<'a>, alias: Option<&'a str>) -> Id {
        let outer = self.shared.as_mut().map(|s| {
            s.next_scope += 1;
            std::mem::replace(&mut s.scope, s.next_scope)
        });
        self.aliases.push(alias);
        let id = self.save(body);
        self.aliases.pop();
        if let (Some(s), Some(scope)) = (&mut self.shared, outer) {
            s.scope = scope;
        }
        id
    }

    fn call(&mut self, kind: &FunctionKind, args: &[&Node]) -> Effect {
        self.effects.0 |= Effects::FAULT;
        let effect = Effect::function(kind);
        match effect {
            Effect::Random => self.effects.0 |= Effects::DRAW,
            Effect::Clock => {
                self.effects.0 |= Effects::CLOCK;
                let literals = args.iter().map(|arg| match arg {
                    Node::String(s) => Literal::Text(s),
                    Node::Null | Node::Bool(_) | Node::Number(_) => Literal::Constant,
                    _ => Literal::Computed,
                });
                if Effect::call(kind, literals) != Effect::Pure {
                    self.effects.0 |= Effects::NO_FOLD;
                }
            }
            Effect::Pure => {}
        }
        effect
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn save(&mut self, node: &'a Node<'a>) -> Id {
        let ptr = std::ptr::from_ref(node);
        if let Some(s) = &self.shared {
            if let Some(&id) = s.nodes.get(&(ptr, s.scope)) {
                self.effects.0 |= id.effects.0;
                return id;
            }
        }
        let parent = std::mem::take(&mut self.effects);
        let expr = match node {
            Node::Null => Expr::Null,
            Node::Bool(v) => Expr::Bool(*v),
            Node::Number(v) => Expr::Number(*v),
            Node::String(v) => {
                // Graph writes also snapshot literal keys containing '$' in V1.
                if v.contains('$') {
                    self.effects.0 |= Effects::BUILT;
                }
                Expr::String((*v).into())
            }
            Node::Identifier(name) => {
                if let Some(depth) = self
                    .aliases
                    .iter()
                    .rev()
                    .position(|alias| *alias == Some(*name))
                {
                    self.effects.0 |= Effects::NO_FOLD;
                    Expr::Pointer(depth as u32)
                } else {
                    // A bare Env read can fail on a scalar or list scope.
                    self.effects.0 |= Effects::READ | Effects::FAULT;
                    if name.starts_with('$') {
                        self.effects.0 |= Effects::BUILT;
                    }
                    if *name == "$" {
                        self.effects.0 |= Effects::DOLLAR | Effects::DYNAMIC_DOLLAR;
                    }
                    Expr::Identifier((*name).into())
                }
            }
            Node::Pointer => {
                self.effects.0 |= Effects::NO_FOLD;
                if self.aliases.is_empty() {
                    self.effects.0 |= Effects::FAULT;
                }
                Expr::Pointer(0)
            }
            Node::Root => {
                self.effects.0 |= Effects::READ | Effects::ROOT | Effects::ROOT_SCOPE;
                Expr::Root
            }
            Node::TemplateString(items) => {
                self.effects.0 |= Effects::FAULT;
                Expr::TemplateString(self.list(items))
            }
            Node::Array(items) => Expr::Array(self.list(items)),
            Node::Object(items) => {
                if items.iter().any(|(key, _)| !matches!(key, Node::String(_))) {
                    self.effects.0 |= Effects::FAULT;
                }
                Expr::Object(self.pairs(items))
            }
            Node::Assignments { list, output } => {
                self.effects.0 |= Effects::WRITE | Effects::FAULT;
                Expr::Assignments {
                    list: self.pairs(list),
                    output: output.map(|n| self.save(n)),
                }
            }
            Node::Closure { body, alias } => {
                self.effects.0 |= Effects::NO_FOLD;
                Expr::Closure(self.scoped(body, *alias))
            }
            Node::Parenthesized(inner) => Expr::Parenthesized(self.save(inner)),
            Node::Member { node, property } => {
                let base = self.save(node);
                if let Node::String(field) = property {
                    // A static path uses nullable lookup for its lexical
                    // head. Only discharge the direct identifier's fault.
                    if matches!(self.tree[base], Expr::Identifier(_)) {
                        self.effects.0 &= !Effects::FAULT;
                    }
                    if matches!(self.tree[base], Expr::Root) && record_key(field) {
                        self.effects.0 &= !Effects::ROOT_SCOPE;
                    }
                    if matches!(node, Node::Identifier("$"))
                        && zen_types::path::DotPath::plain(field)
                    {
                        self.effects.0 &= !Effects::DYNAMIC_DOLLAR;
                    } else if base.effects.reads_dollar() && !zen_types::path::DotPath::plain(field)
                    {
                        self.effects.0 |= Effects::DYNAMIC_DOLLAR;
                    }
                } else {
                    self.effects.0 |= Effects::FAULT;
                }
                Expr::Member {
                    node: base,
                    property: self.save(property),
                }
            }
            Node::Slice { node, from, to } => {
                self.effects.0 |= Effects::FAULT;
                Expr::Slice {
                    node: self.save(node),
                    from: from.map(|n| self.save(n)),
                    to: to.map(|n| self.save(n)),
                }
            }
            Node::Interval {
                left,
                right,
                left_bracket,
                right_bracket,
            } => {
                self.effects.0 |= Effects::FAULT;
                Expr::Interval {
                    left: self.save(left),
                    right: self.save(right),
                    left_bracket: *left_bracket,
                    right_bracket: *right_bracket,
                }
            }
            Node::Conditional {
                condition,
                on_true,
                on_false,
            } => {
                self.effects.0 |= Effects::GUARDED | Effects::FAULT;
                Expr::Conditional {
                    condition: self.save(condition),
                    on_true: self.save(on_true),
                    on_false: self.save(on_false),
                }
            }
            Node::Unary { node, operator } => {
                self.effects.0 |= Effects::FAULT;
                Expr::Unary {
                    node: self.save(node),
                    operator: *operator,
                }
            }
            Node::Binary {
                left,
                right,
                operator,
            } => {
                self.effects.0 |= Effects::FAULT;
                if matches!(operator, Operator::Logical(_)) {
                    self.effects.0 |= Effects::GUARDED;
                }
                Expr::Binary {
                    left: self.save(left),
                    operator: *operator,
                    right: self.save(right),
                }
            }
            Node::FunctionCall { kind, arguments } => {
                let effect = self.call(kind, arguments);
                let draw = if effect == Effect::Random {
                    let mut next = || {
                        let n = self.next_draw;
                        self.next_draw += 1;
                        n
                    };
                    match &mut self.shared {
                        Some(s) => *s.draws.entry(ptr).or_insert_with(next),
                        None => next(),
                    }
                } else {
                    0
                };
                let arguments: Box<[Id]> = if matches!(kind, FunctionKind::Closure(_)) {
                    self.effects.0 |= Effects::GUARDED;
                    arguments
                        .iter()
                        .enumerate()
                        .map(|(i, n)| {
                            if i == 1 && !matches!(n, Node::Closure { .. }) {
                                self.scoped(n, None)
                            } else {
                                self.save(n)
                            }
                        })
                        .collect()
                } else {
                    self.list(arguments)
                };
                if matches!(kind, FunctionKind::Internal(InternalFunction::Keys))
                    && matches!(arguments.as_ref(), [id] if matches!(self.tree[*id], Expr::Root))
                {
                    self.effects.0 &= !Effects::ROOT_SCOPE;
                    self.effects.0 |= Effects::ROOT_KEYS;
                }
                Expr::FunctionCall {
                    kind: kind.clone(),
                    arguments,
                    draw,
                }
            }
            Node::MethodCall {
                kind,
                this,
                arguments,
            } => {
                self.effects.0 |= Effects::FAULT;
                if Effect::method(kind) != Effect::Pure {
                    self.effects.0 |= Effects::CLOCK | Effects::NO_FOLD;
                }
                if matches!(kind, MethodKind::DateMethod(DateMethod::Format))
                    && !match *arguments {
                        [Node::String(s)] => Effect::formats(s),
                        [] => true,
                        _ => false,
                    }
                {
                    self.effects.0 |= Effects::NO_FOLD;
                }
                Expr::MethodCall {
                    kind: kind.clone(),
                    this: self.save(this),
                    arguments: self.list(arguments),
                }
            }
            Node::Error { .. } => {
                self.effects.0 |= Effects::NO_FOLD | Effects::FAULT;
                Expr::Error
            }
        };
        let effects = self.effects;
        self.effects.0 |= parent.0;
        let mut id = Id {
            slot: u32::try_from(self.tree.nodes.len()).expect("expression is too large"),
            effects,
            kind: None,
            element: None,
        };
        if let Some(info) = self.types.and_then(|types| types.get_type(node)) {
            id.kind = Self::type_kind(&info.kind);
            let ty = match &info.kind {
                VariableType::Nullable(ty) => ty.as_ref(),
                ty => ty,
            };
            if let VariableType::Array(inner) = ty {
                id.element = Self::type_kind(inner);
            }
        }
        if let Some(s) = &mut self.shared {
            s.nodes.insert((ptr, s.scope), id);
        }
        self.tree.nodes.push(expr);
        id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exports {
    None,
    Dollar,
    // A chained graph with disjoint outputs and static root reads.
    // Only a record lowering can bind its earlier dollar results.
    Snapshots,
    DynamicDollar,
    Object,
    Named,
}

impl Exports {
    // Snapshots keeps its own copy rule and uses Dollar's prior outputs.
    // Scope lowering switches these stages to DynamicDollar before use.
    pub(super) fn bindings(self) -> Self {
        match self {
            Self::Snapshots => Self::Dollar,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Stages {
    pub exports: Exports,
    pub private_locals: bool,
    independent: bool,
    pub isolated: bool,
}

impl Stages {
    pub(super) fn dynamic(self) -> Self {
        Self {
            exports: Exports::DynamicDollar,
            independent: false,
            ..self
        }
    }

    fn projects(self, root: Id) -> bool {
        self.independent && root.effects.0 & Effects::PRIOR_MEMBER == 0
    }

    pub(super) fn resolve(mode: Mode, roots: &[(Box<str>, Id)]) -> Result<Self, CompilerError> {
        let private_locals = roots.iter().any(|(_, id)| id.effects.assigns());
        let nested = |named: bool| {
            let used = |key: &str| !named || !key.is_empty();
            roots.iter().any(|(a, _)| {
                used(a)
                    && roots
                        .iter()
                        .any(|(b, _)| used(b) && zen_types::path::DotPath::under(b, a))
            })
        };
        let (exports, isolated) = match mode {
            Mode::Cells => {
                return Ok(Self {
                    exports: Exports::None,
                    private_locals: true,
                    isolated: true,
                    independent: false,
                })
            }
            Mode::Named { isolated } => {
                if private_locals || nested(true) {
                    return Err(CompilerError::UnexpectedErrorNode);
                }
                (Exports::Named, isolated)
            }
            Mode::Object => (Exports::Object, false),
            Mode::Outputs { chain } => {
                let exports = if !chain {
                    Exports::None
                } else if private_locals
                    || nested(false)
                    || roots
                        .iter()
                        .any(|(_, id)| id.effects.dynamic_dollar() || id.effects.needs_root_value())
                {
                    Exports::DynamicDollar
                } else if roots.iter().any(|(_, id)| id.effects.reads_root()) {
                    Exports::Snapshots
                } else {
                    Exports::Dollar
                };
                (exports, false)
            }
        };
        let independent = !private_locals
            && matches!(exports, Exports::None | Exports::Dollar)
            && roots
                .iter()
                .all(|(_, id)| !id.effects.reads_root() && !id.effects.reads_dollar());
        Ok(Self {
            exports,
            private_locals,
            isolated,
            independent,
        })
    }
}

pub(super) enum Mode {
    Cells,
    Outputs { chain: bool },
    Object,
    Named { isolated: bool },
}

#[derive(Debug)]
enum Input {
    Single {
        term: Term,
        tree: Tree,
        root: Id,
    },
    Entries {
        stages: Stages,
        tree: Arc<Tree>,
        roots: Box<[(Box<str>, Id)]>,
    },
}

#[derive(Debug)]
pub(super) struct Plan {
    input: Input,
    pub labels: Box<[u64]>,
}

impl Plan {
    /// No mutation can change the incoming scope. A key query needs
    /// its complete shape. Other reads must name each consumed path.
    pub(super) fn record_candidate(&self) -> bool {
        let eligible = |id: &Id| !id.effects.assigns() && !id.effects.needs_root_value();
        match &self.input {
            Input::Single { root, .. } => root.effects.reads_root() && eligible(root),
            Input::Entries { stages, roots, .. } => {
                matches!(stages.exports, Exports::None | Exports::Snapshots)
                    && roots.iter().any(|(_, id)| id.effects.reads_root())
                    && roots.iter().all(|(_, id)| eligible(id))
            }
        }
    }

    // Graph expressions copy the result when the source contains '$',
    // including literal keys. Compiling the lexical rule here means a
    // chain, a projected output and a fused stage all keep the same write.
    pub(super) fn graph_writes(&mut self, entries: &[(&str, &str)]) {
        let Input::Entries { roots, .. } = &mut self.input else {
            unreachable!()
        };
        for ((_, root), (_, source)) in roots.iter_mut().zip(entries) {
            root.effects.0 &= !Effects::BUILT;
            if source.contains('$') {
                root.effects.0 |= Effects::SNAPSHOT;
            }
        }
    }

    pub(super) fn output_stage(&self, index: usize) -> Option<usize> {
        // Synthetic results (an assembled object or an empty program's
        // null) have no source expression to relocate.
        match &self.input {
            Input::Single { .. } => (index == 0).then_some(0),
            Input::Entries { tree, roots, .. } => match &tree.exports {
                Some(exports) => exports.get(index).map(|&i| i as usize),
                None => (index < roots.len()).then_some(index),
            },
        }
    }

    pub(super) fn local_assignments(&self) -> Option<Vec<&str>> {
        let tree: &Tree = match &self.input {
            Input::Single { tree, .. } => tree,
            Input::Entries { tree, .. } => tree,
        };
        let mut names: Vec<&str> = Vec::new();
        // Projection can share an arena with additional outputs. Including
        // their assignments is conservative and avoids revisiting shared
        // subtrees for each root.
        for node in &tree.nodes {
            let Expr::Assignments { list, .. } = node else {
                continue;
            };
            for &(key, _) in list.iter() {
                let Expr::String(name) = &tree[key] else {
                    return None;
                };
                let mut chars = name.chars();
                if !chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
                    || !chars.all(|c| c == '_' || c.is_alphanumeric())
                {
                    return None;
                }
                if !names.contains(&name.as_ref()) {
                    names.push(name.as_ref());
                }
            }
        }
        Some(names)
    }

    pub(super) fn observes_local(&self, name: &str) -> bool {
        self.observes_local_where(name, |_| true)
    }

    // Only ordinary graph outputs have one result per source stage and
    // no implicit named connections. Never discharge a condition, a
    // closure or one arm separately from the result which contains it.
    pub(super) fn snapshots_local(&self, name: &str, detached: impl Fn(usize) -> bool) -> bool {
        let Input::Entries { stages, tree, .. } = &self.input else {
            return false;
        };
        !stages.isolated
            && !stages.private_locals
            && matches!(
                stages.exports,
                Exports::None | Exports::Dollar | Exports::Snapshots
            )
            && tree.exports.is_none()
            && !self.observes_local_where(name, |i| !detached(i))
    }

    fn observes_local_where(&self, name: &str, include: impl Fn(usize) -> bool) -> bool {
        let tree: &Tree = match &self.input {
            Input::Single { tree, .. } => tree,
            Input::Entries { tree, .. } => tree,
        };
        // A subtree may be shared by unrelated scopes. Compute whether it
        // needs the incoming binding, then discharge that requirement only
        // when a preceding unconditional assignment protects every use.
        let mut free = Vec::with_capacity(tree.nodes.len());
        let named = matches!(&self.input, Input::Entries { stages, .. } if stages.exports == Exports::Named);
        let mut bound = tree
            .links
            .iter()
            .filter_map(|(slot, link)| {
                matches!(link, Link::Output { .. } | Link::Missing).then_some(*slot as usize)
            })
            .peekable();
        for (slot, node) in tree.nodes.iter().enumerate() {
            // A stage reads its own inputs at its definition. Its user
            // does not also read a local with the old lexical spelling.
            if named && bound.next_if_eq(&slot).is_some() {
                free.push(false);
                continue;
            }
            let reads = |id: &Id| free[id.slot as usize];
            let observed = match node {
                Expr::Null
                | Expr::Bool(_)
                | Expr::Number(_)
                | Expr::String(_)
                | Expr::Pointer(_) => false,
                Expr::Root | Expr::Error => true,
                Expr::Identifier(key) | Expr::External(key) => {
                    key.as_ref() == name || key.as_ref() == "$root"
                }
                Expr::Qualified(parts) => parts[0].as_ref() == name || parts[0].as_ref() == "$root",
                Expr::Assignments { list, output } => {
                    let mut incoming = true;
                    let mut used = false;
                    for &(key, value) in list.iter() {
                        let Expr::String(target) = &tree[key] else {
                            return true;
                        };
                        if !zen_types::path::DotPath::plain(target) {
                            return true;
                        }
                        used |= incoming && reads(&value);
                        incoming &= target.as_ref() != name;
                    }
                    used || (incoming && output.as_ref().is_some_and(reads))
                }
                Expr::Object(pairs) => pairs.iter().any(|(k, v)| reads(k) || reads(v)),
                Expr::TemplateString(ids)
                | Expr::Array(ids)
                | Expr::FunctionCall { arguments: ids, .. } => ids.iter().any(reads),
                Expr::MethodCall {
                    this, arguments, ..
                } => reads(this) || arguments.iter().any(reads),
                Expr::Closure(id)
                | Expr::Parenthesized(id)
                | Expr::Snapshot(id)
                | Expr::Unary { node: id, .. } => reads(id),
                Expr::Member { node, property } => reads(node) || reads(property),
                Expr::Slice { node, from, to } => {
                    reads(node)
                        || from.as_ref().is_some_and(reads)
                        || to.as_ref().is_some_and(reads)
                }
                Expr::Interval { left, right, .. } | Expr::Binary { left, right, .. } => {
                    reads(left) || reads(right)
                }
                Expr::Conditional {
                    condition,
                    on_true,
                    on_false,
                } => reads(condition) || reads(on_true) || reads(on_false),
            };
            free.push(observed);
        }
        let reads = |id: &Id| free[id.slot as usize] || id.effects.reads_root();
        match &self.input {
            Input::Single { root, .. } => include(0) && reads(root),
            Input::Entries { roots, .. } => roots
                .iter()
                .enumerate()
                .any(|(i, (_, root))| include(i) && reads(root)),
        }
    }

    pub(super) fn compile_node(
        root: &Node,
        hints: Option<&Hints>,
    ) -> Result<Program, CompilerError> {
        let mut capture = Capture {
            shared: Some(Default::default()),
            ..Default::default()
        };
        let root = capture.save(root);
        LaneCompiler::build(&capture.tree, root, hints, false, 0, RootBinding::Scope)
    }

    pub fn single(term: Term, root: &Node, label: u64, types: Option<&TypesProvider>) -> Self {
        let mut capture = Capture {
            types,
            shared: (!matches!(&term, Term::Text(_) | Term::Unary(_))).then(Default::default),
            ..Default::default()
        };
        let root = capture.save(root);
        Self {
            input: Input::Single {
                term,
                tree: capture.tree,
                root,
            },
            labels: if label == 0 {
                Box::default()
            } else {
                Box::new([label])
            },
        }
    }

    pub fn term(&self) -> Option<&Term> {
        match &self.input {
            Input::Single { term, .. } => Some(term),
            _ => None,
        }
    }

    pub fn entries(
        mode: Mode,
        input: &[(&str, &Node)],
        labels: &[u64],
    ) -> Result<Self, CompilerError> {
        let mut capture = Capture {
            shared: Some(Default::default()),
            ..Default::default()
        };
        let mut roots: Box<[(Box<str>, Id)]> = input
            .iter()
            .map(|(name, node)| {
                capture.next_draw = 0;
                if let Some(s) = &mut capture.shared {
                    s.draws.clear();
                    s.nodes.clear();
                }
                (Box::from(*name), capture.save(node))
            })
            .collect();
        let stages = Stages::resolve(mode, &roots)?;
        if stages.independent && stages.exports == Exports::Dollar && roots.len() > 1 {
            capture.tree.mark_prior_members(&mut roots);
        }
        capture
            .tree
            .bind(stages.exports, &roots, &Default::default());
        let labels = if labels.iter().any(|&x| x != 0) {
            labels.into()
        } else {
            Box::default()
        };
        Ok(Self {
            input: Input::Entries {
                stages,
                tree: Arc::new(capture.tree),
                roots,
            },
            labels,
        })
    }

    pub fn effects(&self, index: usize) -> Option<Effects> {
        match &self.input {
            Input::Single { root, .. } => (index == 0).then_some(root.effects),
            Input::Entries { roots, .. } => roots.get(index).map(|(_, id)| id.effects),
        }
    }

    pub fn lower(&self, hints: Option<&Hints>) -> Result<Program, CompilerError> {
        self.lower_with(hints, RootBinding::Scope)
    }

    pub(super) fn lower_with(
        &self,
        hints: Option<&Hints>,
        binding: RootBinding,
    ) -> Result<Program, CompilerError> {
        match &self.input {
            Input::Single { tree, root, .. } => LaneCompiler::build(
                tree,
                *root,
                hints,
                false,
                self.labels.first().copied().unwrap_or_default(),
                binding,
            ),
            Input::Entries {
                stages,
                tree,
                roots,
            } => LaneCompiler::stages(tree, roots, *stages, hints, &self.labels, binding),
        }
    }
    pub fn project(&self, indices: &[usize]) -> Option<Self> {
        let Input::Entries {
            stages,
            roots,
            tree,
        } = &self.input
        else {
            return None;
        };
        if indices.is_empty() || indices.windows(2).any(|w| w[0] >= w[1]) {
            return None;
        }
        let roots = indices
            .iter()
            .map(|&i| roots.get(i).filter(|(_, id)| stages.projects(*id)).cloned())
            .collect::<Option<Box<[_]>>>()?;
        let labels = if self.labels.is_empty() {
            Box::default()
        } else {
            indices
                .iter()
                .map(|&i| self.labels.get(i).copied().unwrap_or(0))
                .collect()
        };
        Some(Self {
            input: Input::Entries {
                stages: *stages,
                roots,
                tree: tree.clone(),
            },
            labels,
        })
    }

    pub fn read(&self, index: usize) -> Option<(String, Option<Const>)> {
        let Input::Entries {
            roots,
            tree,
            stages,
        } = &self.input
        else {
            return None;
        };
        let mut id = roots.get(index)?.1;
        if !stages.projects(id) {
            return None;
        }
        let mut fallback = None;
        if let Expr::Binary {
            left,
            right,
            operator: Operator::Logical(LogicalOperator::NullishCoalescing),
        } = &tree[id]
        {
            fallback = Some(match &tree[*right] {
                Expr::Bool(v) => Const::Bool(*v),
                Expr::Number(v) => Const::Number(*v),
                Expr::String(v) => Const::String(v.clone()),
                _ => return None,
            });
            id = *left;
        }
        let mut path = Vec::new();
        while let Expr::Member {
            node: parent,
            property: key,
        } = &tree[id]
        {
            let Expr::String(name) = &tree[*key] else {
                return None;
            };
            if !zen_types::path::DotPath::plain(name) {
                return None;
            }
            path.push(name.as_ref());
            id = *parent;
        }
        let Expr::Identifier(head) = &tree[id] else {
            return None;
        };
        if head.starts_with(['$', '#']) || !zen_types::path::DotPath::plain(head) {
            return None;
        }
        path.push(head);
        path.reverse();
        Some((path.join("."), fallback))
    }
}

impl Tree {
    // The incoming dollar can be the input itself or a descendant reached
    // through a different name. Like Load::invalidated_by, compare every
    // component. A computed member or whole-object operation has no fixed
    // component. Capture resets its shared nodes between source entries.
    fn mark_prior_members(&self, roots: &mut [(Box<str>, Id)]) {
        let mut written = ahash::HashSet::<&str>::default();
        let mut start = 0;
        for (key, root) in roots {
            let end = root.slot as usize + 1;
            if !written.is_empty() && root.effects.reads_environment()
                && self.nodes[start..end].iter().any(|node| match node {
                    Expr::Identifier(name) | Expr::External(name) => written.contains(name.as_ref()),
                    Expr::Qualified(parts) => parts.iter().any(|p| written.contains(p.as_ref())),
                    Expr::Member { property, .. } => match &self[*property] {
                        Expr::String(field) => written.contains(field.as_ref()),
                        Expr::Number(_) => false,
                        _ => true,
                    },
                    Expr::FunctionCall {
                        kind: FunctionKind::Internal(InternalFunction::Keys | InternalFunction::Values
                            | InternalFunction::Merge | InternalFunction::MergeDeep), ..
                    }
                    | Expr::Binary {
                        operator: Operator::Comparison(ComparisonOperator::In | ComparisonOperator::NotIn), ..
                    } => true,
                    _ => false,
                })
            {
                root.effects.0 |= Effects::PRIOR_MEMBER;
            }
            written.extend(key.split('.'));
            start = end;
        }
    }

    pub fn split_at(&self, id: Id) -> Option<(Id, Arc<str>, usize)> {
        use rust_decimal::prelude::ToPrimitive;
        let Expr::Member { node, property } = self[id] else {
            return None;
        };
        let Expr::Number(index) = self[property] else {
            return None;
        };
        let Expr::FunctionCall {
            kind: FunctionKind::Internal(InternalFunction::Split),
            arguments,
            ..
        } = &self[node]
        else {
            return None;
        };
        let [input, sep] = arguments.as_ref() else {
            return None;
        };
        let Expr::String(separator) = &self[*sep] else {
            return None;
        };
        Some((*input, separator.clone(), index.to_usize()?))
    }
}

impl Plan {
    pub(super) fn link(
        &mut self,
        wires: &super::region::Wires<'_>,
        exports: &[bool],
        observe_prefix: bool,
    ) -> Result<(), CompilerError> {
        let invalid = CompilerError::UnexpectedErrorNode;
        let Input::Entries {
            tree,
            roots,
            stages,
        } = &mut self.input
        else {
            return Err(invalid);
        };
        if exports.len() != roots.len() || !exports.contains(&true) {
            return Err(invalid);
        }
        if observe_prefix && (stages.isolated || exports.contains(&false)) {
            return Err(invalid);
        }
        let tree = Arc::get_mut(tree).ok_or(invalid)?;
        tree.observe_prefix = observe_prefix;
        tree.bind(stages.exports, roots, wires);
        tree.propagate(roots);
        if exports.contains(&false) {
            let mut last: Vec<usize> = (0..roots.len()).collect();
            let mut user = 0;
            for (slot, link) in &tree.links {
                while roots[user].1.slot < *slot {
                    user += 1;
                }
                if let Link::Output { stage, .. } = link {
                    last[*stage] = user;
                }
            }
            tree.retire.resize_with(roots.len(), Vec::new);
            for (stage, end) in last.into_iter().enumerate() {
                if !exports[stage] {
                    tree.retire[end].push(stage);
                }
            }
            tree.exports = Some(
                exports
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &keep)| keep.then_some(i as u32))
                    .collect(),
            );
        }
        Ok(())
    }
}
