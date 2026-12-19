mod bits;
pub(crate) mod builtins;
mod cells;
mod columns;
mod compile;
pub(crate) mod date;
pub(crate) mod effect;
mod exec;
mod foreign;
mod interval;
mod key;
mod mask;
mod ops;
mod output;
mod plan;
mod program;
mod region;
#[doc(hidden)]
pub use region::{Region, Wire};
pub(crate) mod scaled;
mod session;
mod source;
mod term;

#[doc(hidden)]
pub use bits::Bits;
#[doc(hidden)]
pub use cells::{CellEnv, CellSet, Pieces};
pub use columns::{Column, Columns, Dictionary, Values};
#[doc(hidden)]
pub use compile::{Hints, LaneCompiler};
#[doc(hidden)]
pub use exec::{Context, Executor, Fallbacks, Fault, Frame};
pub use foreign::{Decimal128, Float64, Temporal, TimeUnit};
#[doc(hidden)]
pub use key::ShortKey;
#[doc(hidden)]
pub use mask::{LaneSet, Mask, Word, LANES};
pub use output::{Cell, Output, Shape};
#[doc(hidden)]
pub use program::{
    Binary, Binding, ClosureOp, Const, FetchProjection, FoldOp, Kind, Layout, Op, PackedAccess,
    PackedPath, PackedRead, Program, Reg, Step, Subject, SwitchOp,
};
#[doc(hidden)]
pub use scaled::Scaled;
pub use session::{Programs, Session};
#[doc(hidden)]
pub use source::{Reads, SourceInfo};
pub use term::Term;

use crate::context::EvaluationContext;
use crate::lexer::Lexer;
use crate::parser::{Node, Parser};
use crate::scope::Scope;
use crate::variable::Variable;
use crate::{ExpressionKind, IsolateError};
use bumpalo::Bump;
use std::sync::Arc;

pub use plan::Effects;
use plan::Mode;
use plan::Plan;

/// A dense, immutable object column. The engine owns presence, spelling,
/// order and row coordinates. Lane owns subscript and builtin semantics.
#[doc(hidden)]
pub trait RecordView {
    fn member(&self, row: usize, key: &str, field: Option<&str>) -> Variable;
    fn member_is_null(&self, row: usize, key: &str) -> bool {
        matches!(self.member(row, key, None), Variable::Null)
    }
    fn keys(&self, row: usize) -> Vec<Variable>;
}

/// Only Lane resolves offsets, keys, bounds and faults. A whole read
/// uses the producer's insertion ranks and presence, never the projected
/// field directory. Row is the logical parent in this invocation, while
/// start and item are absolute coordinates in the unselected payload.
#[doc(hidden)]
pub trait PackedView {
    fn forwarded(&self) -> bool;
    fn projection(&self, site: u32) -> Option<Projection<'_>>;
    fn element_receivers(&self) -> bool;
    fn receiver(&self, projection: usize, row: usize, item: usize) -> Variable;
    fn item(&self, row: usize, start: usize, item: usize) -> Variable;
    fn list(&self, row: usize, start: usize, end: usize) -> Variable;
}

/// A sealed path consumes exactly this many adjacent literal fields.
/// Missing members, scalar columns and escaping receivers are distinct.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Projection<'a> {
    pub fields: usize,
    pub read: Projected<'a>,
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum Projected<'a> {
    Missing,
    Column(Column<'a>),
    Receiver(usize),
}

impl Projection<'_> {
    fn variable(self, view: &dyn PackedView, row: usize, item: usize) -> Variable {
        match self.read {
            Projected::Missing => Variable::Null,
            Projected::Column(column) => column.variable(item),
            Projected::Receiver(id) => view.receiver(id, row, item),
        }
    }
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum RecordBinding<'a> {
    View(&'a dyn RecordView),
    Packed(&'a dyn PackedView),
    // A proven dedicated path output. Its owner supplies the result,
    // including the Lane failure mask, after all stages have executed.
    Return,
}

/// Reuse the parser and lowering workspace without retaining large arenas
/// after an unusually large expression. A nested compile gets a fresh arena.
fn with_arena<T>(run: impl FnOnce(&Bump) -> T) -> T {
    thread_local! { static ARENA: std::cell::Cell<Bump> = std::cell::Cell::default(); }
    ARENA.with(|slot| {
        let mut bump = slot.take();
        let result = run(&bump);
        bump.reset();
        if bump.allocated_bytes() <= 64 * 1024 {
            slot.set(bump);
        }
        result
    })
}

#[derive(Debug, Clone)]
pub struct LaneProgram {
    program: Arc<Program>,
    kind: ExpressionKind,
    plan: Arc<Plan>,
    constant: Option<Const>,
}

impl LaneProgram {
    pub fn compile(source: &str, kind: ExpressionKind) -> Result<Self, IsolateError> {
        Self::compile_with(source, kind, None)
    }

    pub fn located(source: &str, kind: ExpressionKind, label: u64) -> Result<Self, IsolateError> {
        Self::single(&Self::term(source, &kind), kind, None, label)
    }

    pub fn compile_with(
        source: &str,
        kind: ExpressionKind,
        hints: Option<&Hints>,
    ) -> Result<Self, IsolateError> {
        Self::single(&Self::term(source, &kind), kind, hints, 0)
    }

    pub fn compile_term(term: &Term, label: u64) -> Result<Self, IsolateError> {
        Self::single(term, ExpressionKind::Standard, None, label)
    }

    fn term(source: &str, kind: &ExpressionKind) -> Term {
        match kind {
            ExpressionKind::Standard => Term::text(source),
            ExpressionKind::Unary => Term::unary(source),
        }
    }

    /// Properties of the original expression or output before specialization.
    pub fn effects(&self, index: usize) -> Option<Effects> {
        self.plan.effects(index)
    }

    /// Conservative set of plain assignment targets, including writes in
    /// closures and guarded branches. A caller still needs to prove that
    /// these names cannot escape its expression scope. Dotted, computed or
    /// reserved targets have no such representation.
    pub fn local_assignments(&self) -> Option<Vec<&str>> {
        self.plan.local_assignments()
    }

    /// Can a read observe a binding supplied by an earlier expression?
    /// Assignments shadow only subsequent reads in that same sequence.
    pub fn observes_local(&self, name: &str) -> bool {
        self.plan.observes_local(name)
    }

    pub fn labels(&self) -> &[u64] {
        &self.plan.labels
    }

    fn single(
        term: &Term,
        kind: ExpressionKind,
        hints: Option<&Hints>,
        label: u64,
    ) -> Result<Self, IsolateError> {
        with_arena(|bump| {
            let root = term.node(bump)?;
            let plan = Plan::single(term.clone(), root, label, None);
            let program = plan.lower(hints)?;
            let constant = match kind {
                ExpressionKind::Standard => Const::of(root),
                ExpressionKind::Unary => None,
            };
            Ok(Self {
                program: Arc::new(program),
                kind,
                plan: Arc::new(plan),
                constant,
            })
        })
    }

    /// Obtain a record lowering for an immutable expression. The engine
    /// must supply fields of the actual visible record or use row bindings.
    /// A partial proof would mix scope and column versions of one field.
    #[doc(hidden)]
    pub fn with_record_roots(mut self) -> Self {
        if !self.program.record_roots() && self.plan.record_candidate() {
            if let Ok(program) = self.plan.lower_with(None, program::RootBinding::Record) {
                if !program.opaque() && !program.writes_env && !program.shared_writes {
                    self.program = Arc::new(program);
                }
            }
        }
        self
    }

    /// Specialize the original plan using hints already bound by the engine.
    /// The caller supplies the complete layout signature for its cache.
    #[doc(hidden)]
    pub fn recompile(&self, hints: &Hints) -> Result<Self, IsolateError> {
        let program = self.plan.lower_with(Some(hints), self.program.roots)?;
        Ok(Self {
            program: Arc::new(program),
            kind: self.kind.clone(),
            plan: self.plan.clone(),
            constant: self.constant.clone(),
        })
    }

    /// A direct input path, optionally coalesced with a scalar constant.
    /// Only independent outputs are eligible for column aliasing.
    pub fn output_read(&self, index: usize) -> Option<(String, Option<Const>)> {
        self.plan.read(index)
    }

    /// The result was detached before export and cannot have acquired a
    /// receiver alias through a subsequent shared write.
    #[doc(hidden)]
    pub fn detached_output(&self, index: usize) -> bool {
        !self.program.shared_writes && self.plan.snapshots(index)
    }

    /// Compile a subset of independent outputs, preserving their original labels.
    pub fn project_outputs(&self, indices: &[usize]) -> Option<Self> {
        let plan = self.plan.project(indices)?;
        let program = plan.lower(None).ok()?;
        Some(Self {
            program: Arc::new(program),
            plan: Arc::new(plan),
            kind: self.kind.clone(),
            constant: None,
        })
    }

    pub fn source(&self) -> Option<&str> {
        self.single_term()?.source()
    }

    pub fn single_term(&self) -> Option<&Term> {
        self.plan.term()
    }

    pub fn compile_cells(cells: Arc<[Term]>, labels: &[u64]) -> Result<Self, IsolateError> {
        with_arena(|bump| {
            let roots = cells
                .iter()
                .map(|cell| Ok(("", cell.node(bump)?)))
                .collect::<Result<Vec<_>, IsolateError>>()?;
            Self::entries(&roots, Mode::Cells, labels)
        })
    }

    fn entries(roots: &[(&str, &Node)], mode: Mode, labels: &[u64]) -> Result<Self, IsolateError> {
        Self::from_entries(Plan::entries(mode, roots, labels)?)
    }

    fn from_entries(plan: Plan) -> Result<Self, IsolateError> {
        let program = plan.lower(None)?;
        Ok(Self {
            program: Arc::new(program),
            kind: ExpressionKind::Standard,
            plan: Arc::new(plan),
            constant: None,
        })
    }

    fn unsupported(what: &str) -> IsolateError {
        IsolateError::VMError {
            source: crate::vm::VMError::OpcodeErr {
                opcode: "Compile".to_string(),
                message: format!("{what} is not supported in a combined cell program"),
            },
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn substituted<'b>(
        bump: &'b Bump,
        node: &'b Node<'b>,
        dollar: &'b Node<'b>,
        root: Option<&'b Node<'b>>,
    ) -> Option<&'b Node<'b>> {
        let map = |n: &'b Node<'b>| Self::substituted(bump, n, dollar, root);
        let list = |items: &'b [&'b Node<'b>]| -> Option<&'b [&'b Node<'b>]> {
            let mapped: Vec<&'b Node<'b>> = items.iter().map(|n| map(n)).collect::<Option<_>>()?;
            Some(bump.alloc_slice_copy(&mapped))
        };
        let rebuilt = match node {
            Node::Identifier("$") => return Some(dollar),
            Node::Root => return Some(root.unwrap_or(node)),
            Node::Member {
                node: Node::Root,
                property: Node::String(key),
            } if *key != "$" => return Some(node),
            Node::Null
            | Node::Bool(_)
            | Node::Number(_)
            | Node::String(_)
            | Node::Pointer
            | Node::Identifier(_) => return Some(node),
            Node::TemplateString(parts) => Node::TemplateString(list(parts)?),
            Node::Array(items) => Node::Array(list(items)?),
            Node::Object(pairs) => {
                let mapped: Vec<(&'b Node<'b>, &'b Node<'b>)> = pairs
                    .iter()
                    .map(|(k, v)| Some((map(k)?, map(v)?)))
                    .collect::<Option<_>>()?;
                Node::Object(bump.alloc_slice_copy(&mapped))
            }
            Node::Closure { body, alias } => Node::Closure {
                body: map(body)?,
                alias: *alias,
            },
            Node::Parenthesized(inner) => Node::Parenthesized(map(inner)?),
            Node::Member { node, property } => Node::Member {
                node: map(node)?,
                property: map(property)?,
            },
            Node::Slice { node, from, to } => Node::Slice {
                node: map(node)?,
                from: match from {
                    Some(n) => Some(map(n)?),
                    None => None,
                },
                to: match to {
                    Some(n) => Some(map(n)?),
                    None => None,
                },
            },
            Node::Interval {
                left,
                right,
                left_bracket,
                right_bracket,
            } => Node::Interval {
                left: map(left)?,
                right: map(right)?,
                left_bracket: *left_bracket,
                right_bracket: *right_bracket,
            },
            Node::Conditional {
                condition,
                on_true,
                on_false,
            } => Node::Conditional {
                condition: map(condition)?,
                on_true: map(on_true)?,
                on_false: map(on_false)?,
            },
            Node::Unary { node, operator } => Node::Unary {
                node: map(node)?,
                operator: *operator,
            },
            Node::Binary {
                left,
                operator,
                right,
            } => Node::Binary {
                left: map(left)?,
                operator: *operator,
                right: map(right)?,
            },
            Node::FunctionCall { kind, arguments } => Node::FunctionCall {
                kind: kind.clone(),
                arguments: list(arguments)?,
            },
            Node::MethodCall {
                kind,
                this,
                arguments,
            } => Node::MethodCall {
                kind: kind.clone(),
                this: map(this)?,
                arguments: list(arguments)?,
            },
            Node::Assignments { .. } | Node::Error { .. } => return None,
        };
        Some(bump.alloc(rebuilt))
    }

    pub fn compile_typed(
        source: &str,
        kind: ExpressionKind,
        input: &crate::variable::VariableType,
    ) -> Result<Self, IsolateError> {
        use crate::intellisense::scope::IntelliSenseScope;
        use crate::intellisense::type_provider::TypesProvider;
        with_arena(|bump| {
            let mut lexer = Lexer::new();
            let tokens = lexer.tokenize(bump, source)?;
            let parser = Parser::try_new(&tokens, bump)?;
            let parsed = match kind {
                ExpressionKind::Standard => parser.standard().parse(),
                ExpressionKind::Unary => parser.unary().parse(),
            };
            parsed.error()?;
            let scope = IntelliSenseScope {
                pointer_data: input.shallow_clone(),
                root_data: input.shallow_clone(),
                current_data: input.shallow_clone(),
                ..Default::default()
            };
            let types = TypesProvider::generate(parsed.root, scope, false);
            let plan = Plan::single(Self::term(source, &kind), parsed.root, 0, Some(&types));
            let program = plan.lower(None)?;
            Ok(Self {
                plan: Arc::new(plan),
                program: Arc::new(program),
                kind,
                constant: None,
            })
        })
    }

    pub fn compile_fused(entries: &[(String, String)]) -> Result<Self, IsolateError> {
        Self::compile_fused_terms(
            entries
                .iter()
                .map(|(key, source)| (key.clone(), Term::text(source)))
                .collect(),
        )
    }

    /// Compile sequential named outputs from structured expressions. Like
    /// `compile_fused`, later expressions can read previous named outputs.
    pub fn compile_fused_terms(entries: Arc<[(String, Term)]>) -> Result<Self, IsolateError> {
        with_arena(|bump| {
            let roots = Self::roots(&entries, bump)?;
            let program = Self::entries(&roots, Mode::Named { isolated: true }, &[])?;
            if program.program.draws {
                return Err(Self::unsupported("a draw"));
            }
            Ok(program)
        })
    }

    fn roots<'a>(
        entries: &'a [(String, Term)],
        bump: &'a Bump,
    ) -> Result<Vec<(&'a str, &'a Node<'a>)>, IsolateError> {
        entries
            .iter()
            .map(|(key, term)| Ok((key.as_str(), term.node(bump)?)))
            .collect()
    }

    pub fn compile_many(entries: &[(&str, &str)], chain: bool) -> Result<Self, IsolateError> {
        Self::compile_many_located(entries, chain, &[])
    }

    pub fn compile_many_located(
        entries: &[(&str, &str)],
        chain: bool,
        labels: &[u64],
    ) -> Result<Self, IsolateError> {
        let entries: Vec<_> = entries
            .iter()
            .map(|(key, source)| (key.to_string(), Term::text(source)))
            .collect();
        Self::compile_outputs(&entries, chain, labels)
    }

    /// Compile independent graph destinations, preserving the snapshot
    /// semantics of each write even when there is only one expression.
    #[doc(hidden)]
    pub fn compile_writes(entries: &[(&str, &str)], labels: &[u64]) -> Result<Self, IsolateError> {
        if let [(_, source)] = entries {
            if !source.contains('$') {
                return Self::located(
                    source,
                    ExpressionKind::Standard,
                    labels.first().copied().unwrap_or(0),
                );
            }
        }
        Self::writes(
            entries,
            labels,
            Mode::Outputs {
                chain: entries.len() > 1,
            },
        )
    }

    /// Compile ordered graph writes. The final output is the assembled
    /// object, preceded by the individual stage results for tracing.
    #[doc(hidden)]
    pub fn compile_object(entries: &[(&str, &str)], labels: &[u64]) -> Result<Self, IsolateError> {
        Self::writes(entries, labels, Mode::Object)
    }

    fn writes(entries: &[(&str, &str)], labels: &[u64], mode: Mode) -> Result<Self, IsolateError> {
        with_arena(|bump| {
            let terms: Vec<_> = entries
                .iter()
                .map(|(key, source)| (key.to_string(), Term::text(source)))
                .collect();
            let roots = Self::roots(&terms, bump)?;
            let mut plan = Plan::entries(mode, &roots, labels)?;
            plan.graph_writes(entries);
            Self::from_entries(plan)
        })
    }

    pub fn compile_terms(
        entries: Arc<[(String, Term)]>,
        labels: &[u64],
    ) -> Result<Self, IsolateError> {
        Self::compile_outputs(&entries, false, labels)
    }

    fn compile_outputs(
        entries: &[(String, Term)],
        chain: bool,
        labels: &[u64],
    ) -> Result<Self, IsolateError> {
        with_arena(|bump| {
            let roots = Self::roots(entries, bump)?;
            Self::entries(&roots, Mode::Outputs { chain }, labels)
        })
    }

    pub fn specialize(&self, samples: &[Scope]) -> Result<Self, IsolateError> {
        let mut hints = Hints::default();
        for key in &self.program.keys {
            let segments: smallvec::SmallVec<[&str; 4]> = key.split('.').collect();
            let mut counts = [0usize; 5];
            for scope in samples {
                Self::observe(scope.base(), &segments, &mut counts);
            }
            if let Some(kind) = Self::vote(counts) {
                hints.insert(key.clone(), kind);
            }
        }
        self.recompile(&hints)
    }

    fn vote(counts: [usize; 5]) -> Option<Kind> {
        let [num, bool, str, other, _] = counts;
        let total = num + bool + str + other;
        match total {
            0 => None,
            _ if num * 2 > total => Some(Kind::Num),
            _ if bool * 2 > total => Some(Kind::Bool),
            _ if str * 2 > total => Some(Kind::Str),
            _ => None,
        }
    }

    fn column_hint(columns: &Columns, key: &str) -> Option<Kind> {
        let segments: smallvec::SmallVec<[&str; 4]> = key.split('.').collect();
        let mut end = key.len();
        for split in (1..=segments.len()).rev() {
            let last = segments[split - 1];
            let (name, each) = match last.strip_suffix("[]") {
                Some(name) => (name, true),
                None => (last, false),
            };
            let path = &key[..end - (last.len() - name.len())];
            let Some(i) = columns.find(path) else {
                end = end.saturating_sub(last.len() + 1);
                continue;
            };
            let column = &columns[i].1;
            let rest = &segments[split..];
            if !each
                && rest.is_empty()
                && matches!(column.values, Values::List { .. } | Values::Struct { .. })
            {
                return None;
            }
            let items = column.items().filter(|_| each);
            if let (true, Some(child)) = (rest.is_empty(), items) {
                return match child.kind() {
                    Kind::Dyn => None,
                    kind => Some(kind),
                };
            }
            if let Some(child) = items {
                let mut field = Some(child);
                for segment in rest {
                    field = field.and_then(|f| f.field(segment).copied());
                }
                if let Some(field) = field {
                    return match field.kind() {
                        Kind::Dyn => None,
                        kind => Some(kind),
                    };
                }
            }
            let mut counts = [0usize; 5];
            for row in 0..columns.rows.min(256) {
                let value = column.variable(row);
                match (each, &value) {
                    (true, Variable::Array(items)) => {
                        for item in items.borrow().iter().take(64) {
                            Self::observe(item, rest, &mut counts);
                        }
                    }
                    (true, _) => {}
                    (false, v) => Self::observe(v, rest, &mut counts),
                }
            }
            return Self::vote(counts);
        }
        None
    }

    pub fn specialize_bound(
        &self,
        columns: &Columns,
        bind: &dyn Fn(&str) -> Binding,
    ) -> Result<Self, IsolateError> {
        let mut hints = Hints::default();
        for key in &self.program.keys {
            let kind = match bind(key) {
                Binding::Column(i) => {
                    columns
                        .get(i)
                        .and_then(|(name, column)| match column.kind() {
                            Kind::Dyn => Self::column_hint(columns, name),
                            kind => Some(kind),
                        })
                }
                _ => match columns.find(key).map(|i| columns[i].1.kind()) {
                    Some(Kind::Dyn) | None => Self::column_hint(columns, key),
                    other => other,
                },
            };
            if let Some(kind) = kind {
                hints.insert(key.clone(), kind);
            }
        }
        self.recompile(&hints)
    }

    pub fn specialize_columns(&self, columns: &Columns) -> Result<Self, IsolateError> {
        let mut hints = Hints::default();
        for key in &self.program.keys {
            let exact = columns.find(key).map(|i| columns[i].1.kind());
            let kind = match exact {
                Some(Kind::Dyn) | None => Self::column_hint(columns, key),
                other => other,
            };
            if let Some(kind) = kind {
                hints.insert(key.clone(), kind);
            }
        }
        self.recompile(&hints)
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn observe(value: &Variable, segments: &[&str], counts: &mut [usize; 5]) {
        let Some((segment, rest)) = segments.split_first() else {
            match value {
                Variable::Number(_) => counts[0] += 1,
                Variable::Bool(_) => counts[1] += 1,
                Variable::String(_) => counts[2] += 1,
                Variable::Null => counts[4] += 1,
                _ => counts[3] += 1,
            }
            return;
        };
        let (name, each) = match segment.strip_suffix("[]") {
            Some(name) => (name, true),
            None => (*segment, false),
        };
        let next = match value {
            Variable::Object(o) => o.borrow().get_str(name).cloned().unwrap_or(Variable::Null),
            _ => Variable::Null,
        };
        match (each, &next) {
            (true, Variable::Array(items)) => {
                for item in items.borrow().iter().take(64) {
                    Self::observe(item, rest, counts);
                }
            }
            (true, _) => {}
            (false, v) => Self::observe(v, rest, counts),
        }
    }

    pub fn object_fields(source: &str) -> Option<Vec<(String, String)>> {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&bump, source).ok()?;
        let parsed = Parser::try_new(&tokens, &bump)
            .ok()?
            .with_metadata()
            .standard()
            .parse();
        parsed.error().ok()?;
        let metadata = parsed.metadata.as_ref()?;
        let Node::Object(pairs) = parsed.root else {
            return None;
        };
        let assigns = std::cell::Cell::new(false);
        parsed.root.walk(|n| {
            if matches!(n, Node::Assignments { .. }) {
                assigns.set(true)
            }
        });
        if assigns.get() {
            return None;
        }
        let mut fields: Vec<(String, String)> = Vec::with_capacity(pairs.len());
        for (key, value) in pairs.iter() {
            let Node::String(key) = key else {
                return None;
            };
            if !zen_types::path::DotPath::plain(key) || fields.iter().any(|(k, _)| k == key) {
                return None;
            }
            let (a, b) = metadata.get(&(*value as *const Node as usize))?.span;
            let fragment = source.get(a as usize..b as usize)?;
            let inner = Bump::new();
            let mut relexer = Lexer::new();
            let retokens = relexer.tokenize(&inner, fragment).ok()?;
            let reparsed = Parser::try_new(&retokens, &inner).ok()?.standard().parse();
            if reparsed.error().is_err() || reparsed.root != *value {
                return None;
            }
            fields.push((key.to_string(), fragment.to_string()));
        }
        Some(fields)
    }

    pub fn standard(source: &str) -> Result<Self, IsolateError> {
        Self::compile(source, ExpressionKind::Standard)
    }

    pub fn unary(source: &str) -> Result<Self, IsolateError> {
        Self::compile(source, ExpressionKind::Unary)
    }

    pub fn kind(&self) -> &ExpressionKind {
        &self.kind
    }

    pub fn path(&self) -> Option<&str> {
        let p = self.program();
        if p.record_roots() {
            // Unconditional forwarding has no guard for a local override.
            return None;
        }
        match (p.steps.as_slice(), &p.layout, p.outputs.is_empty()) {
            ([step], None, true) => match &step.op {
                Op::Env { dst, site, .. } | Op::Path { dst, site, .. } if *dst == p.out => {
                    p.site_keys.get(*site as usize)?.as_deref()
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn literal(&self) -> Option<Variable> {
        if let Some(constant) = &self.constant {
            return Some(constant.variable());
        }
        self.constant_output().map(Const::variable)
    }

    fn constant_output(&self) -> Option<&Const> {
        let p = self.program();
        match (p.steps.as_slice(), &p.layout, p.outputs.is_empty()) {
            ([step], None, true) => match step.op {
                Op::Const { dst, id } if dst == p.out => p.consts.get(id as usize),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn program(&self) -> &Program {
        &self.program
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct GraphRun {
    owned: bool,
    traced: bool,
}

#[derive(Debug, Default)]
pub struct LaneRunner {
    frames: Vec<Frame<Word>>,
    wide: Vec<Frame<Mask>>,
    rows: Vec<u32>,
    scopes: Vec<Scope>,
    graph: GraphRun,
    // Every kernel in one engine invocation borrows the same runner.
    // A weak owner can identify this invocation without pinning frames,
    // result variables or the source descriptor.
    packed_owner: std::cell::OnceCell<std::rc::Rc<()>>,
}

impl LaneRunner {
    #[doc(hidden)]
    pub fn packed_owner(&self) -> &std::rc::Rc<()> {
        self.packed_owner.get_or_init(|| std::rc::Rc::new(()))
    }

    #[doc(hidden)]
    pub fn active_packed_owner(&self) -> Option<&std::rc::Rc<()>> {
        self.packed_owner.get()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// An owned scope is private to a graph row or a stateful session.
    /// Never mark borrowed request data as owned.
    #[doc(hidden)]
    pub fn with_graph_inputs(mut self, owned: bool, traced: bool) -> Self {
        self.graph = GraphRun { owned, traced };
        self
    }

    fn frames(&mut self, program: &Program) {
        if self.frames.len() < program.frames {
            self.frames.resize_with(program.frames, Frame::default);
        }
    }

    fn wide(&mut self, program: &Program) {
        if self.wide.len() < program.frames {
            self.wide.resize_with(program.frames, Frame::default);
        }
    }

    thread_local! {
        static FOLD: std::cell::RefCell<Vec<Frame<Word>>> = Default::default();
    }

    pub(crate) fn constant(program: &Program) -> Option<Variable> {
        Self::FOLD.with_borrow_mut(|frames| {
            if frames.len() < program.frames {
                frames.resize_with(program.frames, Frame::default);
            }
            let roots = [Scope::default()];
            let context = EvaluationContext::default();
            let mut ctx = Context::new(program, &roots, &context);
            Executor::run(program, frames, &mut ctx, &[0]);
            frames.first_mut()?.take_result(program, 0).ok()
        })
    }

    pub fn evaluate_one(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scope: &Scope,
    ) -> Result<Variable, IsolateError> {
        let p = program.program();
        self.frames(p);
        let roots = std::slice::from_ref(scope);
        let mut ctx = Context::for_rows(p, roots, context, self.graph);
        Executor::run(p, &mut self.frames, &mut ctx, &[0]);
        self.frames[0]
            .take_result(p, 0)
            .map_err(|source| IsolateError::VMError { source })
    }

    pub fn evaluate(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
    ) -> Vec<Result<Variable, IsolateError>> {
        let mut out = Vec::with_capacity(scopes.len());
        self.evaluate_with(program, context, scopes, |_, r| out.push(r));
        out
    }

    pub fn evaluate_with(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        mut sink: impl FnMut(usize, Result<Variable, IsolateError>),
    ) {
        let p = program.program();
        self.frames(p);
        for (start, n) in Executor::blocks(scopes.len(), Word::LANES, p.draws, context, |i| i) {
            let roots = &scopes[start..start + n];
            self.rows.clear();
            self.rows.extend(0..n as u32);
            let mut ctx = Context::for_rows(p, roots, context, self.graph);
            ctx.first = start;
            Executor::run(p, &mut self.frames, &mut ctx, &self.rows);
            let frame = &mut self.frames[0];
            for lane in 0..n {
                let result = frame
                    .take_result(p, lane)
                    .map_err(|source| IsolateError::VMError { source });
                sink(start + lane, result);
            }
        }
    }

    pub fn evaluate_many(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        mask: Option<&[bool]>,
        mut sink: impl FnMut(usize, Option<Result<Vec<Variable>, (usize, IsolateError)>>),
    ) {
        let p = program.program();
        self.frames(p);
        for (start, n) in Executor::blocks(scopes.len(), Word::LANES, p.draws, context, |i| i) {
            let roots = &scopes[start..start + n];
            self.rows.clear();
            self.rows.extend(0..roots.len() as u32);
            let mut ctx = Context::for_rows(p, roots, context, self.graph);
            ctx.first = start;
            let Some((frame, _)) = self.frames.split_first_mut() else {
                return;
            };
            Executor::enter_top(p, frame, &self.rows);
            if let Some(mask) = mask {
                let mut bits = Word::none(roots.len());
                for l in (0..roots.len()).filter(|l| mask.get(start + l).copied().unwrap_or(false))
                {
                    bits.set(l);
                }
                frame.restrict(bits);
            }
            Executor::execute_top(p, &mut self.frames, &mut ctx);
            let frame = &mut self.frames[0];
            for lane in 0..roots.len() {
                if !frame.active(lane) {
                    sink(start + lane, None);
                    continue;
                }
                let result = match frame.take_result(p, lane) {
                    Ok(_) => Ok(frame.outputs(p, lane)),
                    Err(source) => Err((
                        frame.stage_of(lane) as usize,
                        IsolateError::VMError { source },
                    )),
                };
                sink(start + lane, Some(result));
            }
        }
    }

    fn bindings(p: &Program, bind: &dyn Fn(&str) -> Binding) -> Vec<Binding> {
        p.site_keys
            .iter()
            .map(|key| match key.as_deref() {
                Some(k) if !p.writes_env || Term::field_at(k).is_some() => bind(k),
                _ => Binding::Row,
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_bound(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        columns: &Columns,
        bind: &dyn Fn(&str) -> Binding,
        subset: Option<&[usize]>,
        mut sink: impl FnMut(usize, Result<Vec<Variable>, (usize, IsolateError)>),
    ) {
        let p = program.program();
        let bound = Self::bindings(p, bind);
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        match total <= Word::LANES {
            true => {
                self.frames(p);
                self.frames.iter_mut().for_each(Frame::forget);
                let (frames, rows) = (&mut self.frames, &mut self.rows);
                Self::bound_blocks(
                    self.graph,
                    p,
                    context,
                    frames,
                    rows,
                    scopes,
                    columns,
                    &bound,
                    subset,
                    Word::LANES,
                    &mut sink,
                );
            }
            false => {
                self.wide(p);
                self.wide.iter_mut().for_each(Frame::forget);
                let (frames, rows) = (&mut self.wide, &mut self.rows);
                Self::bound_blocks(
                    self.graph, p, context, frames, rows, scopes, columns, &bound, subset, LANES,
                    &mut sink,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_bound_into(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        columns: &Columns,
        bind: &dyn Fn(&str) -> Binding,
        subset: Option<&[usize]>,
        outs: &mut Vec<Output>,
        failure: impl FnMut(usize, usize, Fault),
    ) {
        let p = program.program();
        let bound = Self::bindings(p, bind);
        self.evaluate_sites(
            program, context, scopes, columns, &bound, subset, outs, failure,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_sites(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        columns: &Columns,
        bound: &[Binding],
        subset: Option<&[usize]>,
        outs: &mut Vec<Output>,
        failure: impl FnMut(usize, usize, Fault),
    ) {
        self.evaluate_records(
            program,
            context,
            scopes,
            columns,
            bound,
            &[],
            subset,
            outs,
            failure,
        );
    }

    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_records(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        columns: &Columns,
        bound: &[Binding],
        records: &[(usize, RecordBinding<'_>)],
        subset: Option<&[usize]>,
        outs: &mut Vec<Output>,
        mut failure: impl FnMut(usize, usize, Fault),
    ) {
        let p = program.program();
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        let regs: smallvec::SmallVec<[Reg; 4]> = match p.outputs.is_empty() {
            true => smallvec::smallvec![p.out],
            false => p.outputs.iter().copied().collect(),
        };
        outs.resize_with(regs.len(), Output::new);
        for (reg, out) in regs.iter().zip(outs.iter_mut()) {
            match (&p.layout, p.outputs.is_empty()) {
                (Some(layout), true) => out.reset_layout(layout, &p.kinds, total),
                _ => out.reset(p.kinds[*reg as usize], total),
            }
        }
        let mut sink = |at: usize, stage: usize, fault| failure(at, stage, fault);
        match total <= Word::LANES {
            true => {
                self.frames(p);
                self.frames.iter_mut().for_each(Frame::forget);
                let (frames, rows) = (&mut self.frames, &mut self.rows);
                Self::export_blocks(
                    self.graph,
                    p,
                    context,
                    frames,
                    rows,
                    scopes,
                    columns,
                    bound,
                    records,
                    subset,
                    Word::LANES,
                    outs,
                    &mut sink,
                );
            }
            false => {
                self.wide(p);
                self.wide.iter_mut().for_each(Frame::forget);
                let (frames, rows) = (&mut self.wide, &mut self.rows);
                Self::export_blocks(
                    self.graph, p, context, frames, rows, scopes, columns, bound, records, subset,
                    LANES, outs, &mut sink,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn export_blocks<M: LaneSet>(
        graph: GraphRun,
        p: &Program,
        context: &EvaluationContext,
        frames: &mut [Frame<M>],
        rows: &mut Vec<u32>,
        scopes: &[Scope],
        columns: &Columns,
        bound: &[Binding],
        records: &[(usize, RecordBinding<'_>)],
        subset: Option<&[usize]>,
        width: usize,
        outs: &mut [Output],
        sink: &mut dyn FnMut(usize, usize, Fault),
    ) {
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        let blocks = Executor::blocks(total, width, p.draws, context, |i| match subset {
            None => i,
            Some(list) => list[i],
        });
        let element_receivers = records.iter().any(|(_, binding)| {
            matches!(binding, RecordBinding::Packed(view) if view.element_receivers())
        });
        for (start, n) in blocks {
            rows.clear();
            let (roots, base) = match subset {
                None => {
                    rows.extend(0..n as u32);
                    (&scopes[start..start + n], start)
                }
                Some(list) => {
                    rows.extend(list[start..start + n].iter().map(|&r| r as u32));
                    (scopes, 0)
                }
            };
            let mut ctx = Context::bound(p, roots, columns, bound, base, context, graph);
            ctx.records = records;
            ctx.element_receivers = element_receivers;
            Executor::run(p, frames, &mut ctx, rows);
            let Some(frame) = frames.first_mut() else {
                return;
            };
            frame.export_outputs(p, outs, start, n, &mut *sink);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bound_blocks<M: LaneSet>(
        graph: GraphRun,
        p: &Program,
        context: &EvaluationContext,
        frames: &mut [Frame<M>],
        rows: &mut Vec<u32>,
        scopes: &[Scope],
        columns: &Columns,
        bound: &[Binding],
        subset: Option<&[usize]>,
        width: usize,
        sink: &mut impl FnMut(usize, Result<Vec<Variable>, (usize, IsolateError)>),
    ) {
        let many = !p.outputs.is_empty();
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        let blocks = Executor::blocks(total, width, p.draws, context, |i| match subset {
            None => i,
            Some(list) => list[i],
        });
        for (start, n) in blocks {
            rows.clear();
            let (roots, base) = match subset {
                None => {
                    rows.extend(0..n as u32);
                    (&scopes[start..start + n], start)
                }
                Some(list) => {
                    rows.extend(list[start..start + n].iter().map(|&r| r as u32));
                    (scopes, 0)
                }
            };
            let mut ctx = Context::bound(p, roots, columns, bound, base, context, graph);
            Executor::run(p, frames, &mut ctx, rows);
            let Some(frame) = frames.first_mut() else {
                return;
            };
            for lane in 0..n {
                let row = match subset {
                    None => start + lane,
                    Some(list) => list[start + lane],
                };
                let result = match frame.take_result(p, lane) {
                    Ok(value) => Ok(match many {
                        true => frame.outputs(p, lane),
                        false => vec![value],
                    }),
                    Err(source) => Err((
                        frame.stage_of(lane) as usize,
                        IsolateError::VMError { source },
                    )),
                };
                sink(row, result);
            }
        }
    }

    pub fn evaluate_columns(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        columns: &Columns,
        mut sink: impl FnMut(usize, Result<Variable, IsolateError>),
    ) {
        let p = program.program();
        self.columnar(p, context, columns, |frame, start, n| {
            for lane in 0..n {
                let result = frame
                    .take_result(p, lane)
                    .map_err(|source| IsolateError::VMError { source });
                sink(start + lane, result);
            }
        });
    }

    pub fn evaluate_columns_into(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        columns: &Columns,
        out: &mut Output,
    ) {
        let p = program.program();
        match &p.layout {
            Some(layout) => out.reset_layout(layout, &p.kinds, columns.rows),
            None => out.reset(p.kinds[p.out as usize], columns.rows),
        }
        if program
            .constant_output()
            .is_some_and(|c| out.fill_constant(c))
        {
            return;
        }
        self.columnar(p, context, columns, |frame, start, n| {
            frame.export(p, out, start, n)
        });
    }

    pub fn evaluate_columns_many(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        columns: &Columns,
        outs: &mut Vec<Output>,
        mut failure: impl FnMut(usize, usize, Fault),
    ) {
        let p = program.program();
        let regs: &[Reg] = match p.outputs.is_empty() {
            true => std::slice::from_ref(&p.out),
            false => &p.outputs,
        };
        outs.resize_with(regs.len(), Output::new);
        for (reg, out) in regs.iter().zip(outs.iter_mut()) {
            match (&p.layout, p.outputs.is_empty()) {
                (Some(layout), true) => out.reset_layout(layout, &p.kinds, columns.rows),
                _ => out.reset(p.kinds[*reg as usize], columns.rows),
            }
        }
        if program
            .constant_output()
            .is_some_and(|c| outs[0].fill_constant(c))
        {
            return;
        }
        self.columnar(p, context, columns, |frame, start, n| {
            frame.export_outputs(p, outs, start, n, &mut failure)
        });
    }

    fn columnar(
        &mut self,
        p: &Program,
        context: &EvaluationContext,
        columns: &Columns,
        mut chunk: impl FnMut(&mut Frame<Mask>, usize, usize),
    ) {
        self.wide(p);
        let bound = Self::bindings(p, &|key| columns.bind(key));
        let rows = p.needs_rows(&bound);
        let roots = match rows {
            true => p.row_roots(&bound),
            false => None,
        };
        self.wide.iter_mut().for_each(Frame::forget);
        for (start, n) in Executor::blocks(columns.rows, LANES, p.draws, context, |i| i) {
            self.scopes.clear();
            if rows {
                self.scopes.extend((start..start + n).map(|r| {
                    Scope::new(match &roots {
                        Some(roots) => columns.row_of(roots, r),
                        None => columns.row(r),
                    })
                }));
            }
            let mut ctx = Context::columnar(p, &self.scopes, columns, &bound, start, context);
            Executor::run_dense(p, &mut self.wide, &mut ctx, n);
            chunk(&mut self.wide[0], start, n);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Backend {
    pub(crate) owned: bool,
    pub(crate) programs: Option<Arc<Programs>>,
    standard: ahash::HashMap<String, LaneProgram>,
    unary: ahash::HashMap<String, LaneProgram>,
}

impl Backend {
    thread_local! {
        static RUNNER: std::cell::RefCell<LaneRunner> = std::cell::RefCell::new(LaneRunner::new());
    }

    pub(crate) fn run(
        &mut self,
        source: &str,
        kind: ExpressionKind,
        scope: &Scope,
        context: &EvaluationContext,
    ) -> Result<Variable, IsolateError> {
        let cached = self
            .programs
            .as_ref()
            .and_then(|p| p.get(source, &kind))
            .flatten();
        let program = if let Some(program) = cached {
            program
        } else {
            let programs = match kind {
                ExpressionKind::Standard => &mut self.standard,
                ExpressionKind::Unary => &mut self.unary,
            };
            if !programs.contains_key(source) {
                let program = LaneProgram::compile(source, kind)?;
                programs.insert(source.to_string(), program);
            }
            &programs[source]
        };
        let mut runner = Self::RUNNER.take().with_graph_inputs(self.owned, false);
        let result = runner.evaluate_one(program, context, scope);
        Self::RUNNER.set(runner);
        result
    }
}
