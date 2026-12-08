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
mod kernel;
mod key;
mod mask;
mod ops;
mod output;
mod program;
pub(crate) mod scaled;
mod session;
mod source;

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
    Binary, Binding, ClosureOp, Const, FoldOp, Kind, Layout, Op, Program, Reg, Step, Subject,
    SwitchOp,
};
#[doc(hidden)]
pub use scaled::Scaled;
pub use session::{Programs, Session};
#[doc(hidden)]
pub use source::{Reads, SourceInfo};

use crate::context::EvaluationContext;
use crate::lexer::Lexer;
use crate::parser::{Node, Parser};
use crate::scope::Scope;
use crate::variable::Variable;
use crate::{ExpressionKind, IsolateError};
use bumpalo::Bump;
use kernel::Kernel;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone)]
enum Source {
    Single(std::sync::Arc<str>),
    Many(std::sync::Arc<[(String, String)]>, bool),
    Cells(std::sync::Arc<[(String, Option<String>)]>),
    Fused(std::sync::Arc<[Fusion]>),
}

#[derive(Debug, Clone)]
#[doc(hidden)]
pub enum Fusion {
    Output {
        key: String,
        source: String,
    },
    Hidden {
        key: String,
        source: String,
    },
    Rules {
        key: String,
        rules: Vec<(Vec<(String, String)>, String)>,
    },
}

#[derive(Debug, Clone)]
pub struct LaneProgram {
    program: Program,
    kind: ExpressionKind,
    source: Source,
    constant: Option<Const>,
    hints: Option<Arc<Hints>>,
    kernel: OnceLock<Option<Arc<Kernel>>>,
    labels: Arc<[u64]>,
}

impl LaneProgram {
    pub fn compile(source: &str, kind: ExpressionKind) -> Result<Self, IsolateError> {
        Self::compile_with(source, kind, None)
    }

    pub fn located(source: &str, kind: ExpressionKind, label: u64) -> Result<Self, IsolateError> {
        Self::single(source, kind, None, label)
    }

    pub fn compile_with(
        source: &str,
        kind: ExpressionKind,
        hints: Option<&Hints>,
    ) -> Result<Self, IsolateError> {
        Self::single(source, kind, hints, 0)
    }

    pub fn labels(&self) -> &[u64] {
        &self.labels
    }

    fn single(
        source: &str,
        kind: ExpressionKind,
        hints: Option<&Hints>,
        label: u64,
    ) -> Result<Self, IsolateError> {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&bump, source)?;
        let parser = Parser::try_new(&tokens, &bump)?;
        let parsed = match kind {
            ExpressionKind::Standard => parser.standard().parse(),
            ExpressionKind::Unary => parser.unary().parse(),
        };
        parsed.error()?;
        let program = LaneCompiler::compile_located(parsed.root, hints, label)?;
        let constant = match kind {
            ExpressionKind::Standard => Const::of(parsed.root),
            ExpressionKind::Unary => None,
        };
        Ok(Self {
            program,
            kind,
            source: Source::Single(source.into()),
            constant,
            hints: hints.map(|h| Arc::new(h.clone())),
            kernel: OnceLock::new(),
            labels: match label {
                0 => Arc::from([]),
                label => Arc::from([label]),
            },
        })
    }

    fn recompile(&self, hints: &Hints) -> Result<Self, IsolateError> {
        match &self.source {
            Source::Single(source) => Self::single(
                source,
                self.kind.clone(),
                Some(hints),
                self.labels.first().copied().unwrap_or(0),
            ),
            Source::Many(entries, chain) => {
                let refs: Vec<(&str, &str)> = entries
                    .iter()
                    .map(|(k, s)| (k.as_str(), s.as_str()))
                    .collect();
                Self::compile_many_with(&refs, *chain, Some(hints), &self.labels)
            }
            Source::Cells(cells) => {
                let refs: Vec<(&str, Option<&str>)> = cells
                    .iter()
                    .map(|(s, f)| (s.as_str(), f.as_deref()))
                    .collect();
                Self::compile_cells_with(&refs, Some(hints))
            }
            Source::Fused(entries) => Self::compile_fused_with(entries, Some(hints)),
        }
    }

    pub fn source(&self) -> Option<&str> {
        match &self.source {
            Source::Single(source) => Some(source),
            _ => None,
        }
    }

    pub fn compile_cells(cells: &[(&str, Option<&str>)]) -> Result<Self, IsolateError> {
        Self::compile_cells_with(cells, None)
    }

    fn compile_cells_with(
        cells: &[(&str, Option<&str>)],
        hints: Option<&Hints>,
    ) -> Result<Self, IsolateError> {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let mut roots = Vec::with_capacity(cells.len());
        for (index, (source, field)) in cells.iter().enumerate() {
            let tokens = lexer.tokenize(&bump, source)?;
            let parser = Parser::try_new(&tokens, &bump)?;
            let root = match field {
                Some(field) => {
                    let parsed = parser.unary().parse();
                    parsed.error()?;
                    let tokens = lexer.tokenize(&bump, field)?;
                    let target = Parser::try_new(&tokens, &bump)?.standard().parse();
                    target.error()?;
                    Self::rooted(&bump, parsed.root, target.root)
                        .ok_or_else(|| Self::unsupported("cell"))?
                }
                None => {
                    let parsed = parser.standard().parse();
                    parsed.error()?;
                    parsed.root
                }
            };
            let key: &str = bump.alloc_str(&format!("c{index}"));
            roots.push((key, root));
        }
        let program = LaneCompiler::compile_isolated(&roots, hints)?;
        if program.draws {
            return Err(Self::unsupported("a draw"));
        }
        let owned: Vec<(String, Option<String>)> = cells
            .iter()
            .map(|(s, f)| (s.to_string(), f.map(str::to_string)))
            .collect();
        Ok(Self {
            program,
            kind: ExpressionKind::Standard,
            source: Source::Cells(owned.into()),
            constant: None,
            hints: None,
            kernel: OnceLock::from(None),
            labels: Arc::from([]),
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
    fn rooted<'b>(bump: &'b Bump, node: &'b Node<'b>, root: &'b Node<'b>) -> Option<&'b Node<'b>> {
        let map = |n: &'b Node<'b>| Self::rooted(bump, n, root);
        let list = |items: &'b [&'b Node<'b>]| -> Option<&'b [&'b Node<'b>]> {
            let mapped: Vec<&'b Node<'b>> = items.iter().map(|n| map(n)).collect::<Option<_>>()?;
            Some(bump.alloc_slice_copy(&mapped))
        };
        let rebuilt = match node {
            Node::Identifier("$") => return Some(root),
            Node::Null
            | Node::Bool(_)
            | Node::Number(_)
            | Node::String(_)
            | Node::Pointer
            | Node::Identifier(_)
            | Node::Root => return Some(node),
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
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let tokens = lexer.tokenize(&bump, source)?;
        let parser = Parser::try_new(&tokens, &bump)?;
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
        let program = LaneCompiler::compile_typed(parsed.root, None, Some(&types))?;
        Ok(Self {
            program,
            kind,
            source: Source::Single(source.into()),
            constant: None,
            hints: None,
            kernel: OnceLock::new(),
            labels: Arc::from([]),
        })
    }

    pub fn compile_fused(entries: &[Fusion]) -> Result<Self, IsolateError> {
        Self::compile_fused_with(entries, None)
    }

    fn compile_fused_with(entries: &[Fusion], hints: Option<&Hints>) -> Result<Self, IsolateError> {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let mut roots: Vec<(&str, &Node, bool)> = Vec::with_capacity(entries.len());
        for entry in entries {
            let (key, root, output) = match entry {
                Fusion::Output { key, source } | Fusion::Hidden { key, source } => {
                    let tokens = lexer.tokenize(&bump, source)?;
                    let parsed = Parser::try_new(&tokens, &bump)?.standard().parse();
                    parsed.error()?;
                    (
                        key.as_str(),
                        parsed.root,
                        matches!(entry, Fusion::Output { .. }),
                    )
                }
                Fusion::Rules { key, rules } => {
                    let mut targets: Vec<(&str, &Node)> = Vec::new();
                    for (field, _) in rules.iter().flat_map(|(cells, _)| cells.iter()) {
                        if targets.iter().any(|(f, _)| *f == field.as_str()) {
                            continue;
                        }
                        let tokens = lexer.tokenize(&bump, field)?;
                        let parsed = Parser::try_new(&tokens, &bump)?.standard().parse();
                        parsed.error()?;
                        targets.push((field.as_str(), parsed.root));
                    }
                    let mut chain: &Node = bump.alloc(Node::Null);
                    for (cells, value) in rules.iter().rev() {
                        let tokens = lexer.tokenize(&bump, value)?;
                        let parsed = Parser::try_new(&tokens, &bump)?.standard().parse();
                        parsed.error()?;
                        let on_true = parsed.root;
                        let mut condition: Option<&Node> = None;
                        for (field, cell) in cells {
                            let tokens = lexer.tokenize(&bump, cell)?;
                            let parsed = Parser::try_new(&tokens, &bump)?.unary().parse();
                            parsed.error()?;
                            let closure = std::cell::Cell::new(false);
                            parsed.root.walk(|node| {
                                if matches!(node, Node::Closure { .. }) {
                                    closure.set(true);
                                }
                            });
                            if closure.get() {
                                return Err(Self::unsupported("closure in rule"));
                            }
                            let target = targets
                                .iter()
                                .find(|(f, _)| *f == field.as_str())
                                .map(|(_, node)| *node)
                                .ok_or_else(|| Self::unsupported("rule"))?;
                            let test = Self::rooted(&bump, parsed.root, target)
                                .ok_or_else(|| Self::unsupported("rule"))?;
                            condition = Some(match condition {
                                None => test,
                                Some(left) => bump.alloc(Node::Binary {
                                    left,
                                    operator: crate::lexer::Operator::Logical(
                                        crate::lexer::LogicalOperator::And,
                                    ),
                                    right: test,
                                }),
                            });
                        }
                        chain = bump.alloc(Node::Conditional {
                            condition: condition.unwrap_or_else(|| bump.alloc(Node::Bool(true))),
                            on_true,
                            on_false: chain,
                        });
                    }
                    (key.as_str(), chain, true)
                }
            };
            roots.push((key, root, output));
        }
        let program = LaneCompiler::compile_named(&roots, hints)?;
        if program.draws {
            return Err(Self::unsupported("a draw"));
        }
        Ok(Self {
            program,
            kind: ExpressionKind::Standard,
            source: Source::Fused(entries.to_vec().into()),
            constant: None,
            hints: hints.map(|h| Arc::new(h.clone())),
            kernel: OnceLock::from(None),
            labels: Arc::from([]),
        })
    }

    pub fn compile_many(entries: &[(&str, &str)], chain: bool) -> Result<Self, IsolateError> {
        Self::compile_many_with(entries, chain, None, &[])
    }

    pub fn compile_many_located(
        entries: &[(&str, &str)],
        chain: bool,
        labels: &[u64],
    ) -> Result<Self, IsolateError> {
        Self::compile_many_with(entries, chain, None, labels)
    }

    fn compile_many_with(
        entries: &[(&str, &str)],
        chain: bool,
        hints: Option<&Hints>,
        labels: &[u64],
    ) -> Result<Self, IsolateError> {
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        let mut roots = Vec::with_capacity(entries.len());
        for (key, source) in entries {
            let tokens = lexer.tokenize(&bump, source)?;
            let parsed = Parser::try_new(&tokens, &bump)?.standard().parse();
            parsed.error()?;
            roots.push((*key, parsed.root));
        }
        let program = LaneCompiler::compile_many_located(&roots, chain, hints, labels)?;
        let owned: Vec<(String, String)> = entries
            .iter()
            .map(|(k, s)| (k.to_string(), s.to_string()))
            .collect();
        Ok(Self {
            program,
            kind: ExpressionKind::Standard,
            source: Source::Many(owned.into(), chain),
            constant: None,
            hints: hints.map(|h| Arc::new(h.clone())),
            kernel: OnceLock::new(),
            labels: match labels.iter().any(|&label| label != 0) {
                true => Arc::from(labels),
                false => Arc::from([]),
            },
        })
    }

    pub fn specialize(&self, samples: &[Scope]) -> Result<Self, IsolateError> {
        let mut hints = Hints::default();
        for key in &self.program.keys {
            let segments: Vec<&str> = key.split('.').collect();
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
        let segments: Vec<&str> = key.split('.').collect();
        for split in (1..=segments.len()).rev() {
            let last = segments[split - 1];
            let (name, each) = match last.strip_suffix("[]") {
                Some(name) => (name, true),
                None => (last, false),
            };
            let mut path = segments[..split - 1].join(".");
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(name);
            let Some(i) = columns.find(&path) else {
                continue;
            };
            let column = &columns.columns[i].1;
            let rest = &segments[split..];
            if let (true, true, Values::List { child, .. }) = (each, rest.is_empty(), column.values)
            {
                return match child.kind() {
                    Kind::Dyn => None,
                    kind => Some(kind),
                };
            }
            if let (true, Values::List { child, .. }) = (each, column.values) {
                let mut field = Some(child.column());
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
                        .columns
                        .get(i)
                        .and_then(|(name, column)| match column.kind() {
                            Kind::Dyn => Self::column_hint(columns, name),
                            kind => Some(kind),
                        })
                }
                _ => match columns.find(key).map(|i| columns.columns[i].1.kind()) {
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
            let exact = columns.find(key).map(|i| columns.columns[i].1.kind());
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
        let mut fields: Vec<(String, String)> = Vec::with_capacity(pairs.len());
        for (key, value) in pairs.iter() {
            let Node::String(key) = key else {
                return None;
            };
            if key.is_empty() || key.contains('.') || fields.iter().any(|(k, _)| k == key) {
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
        let p = &self.program;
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
        let p = &self.program;
        match (p.steps.as_slice(), &p.layout, p.outputs.is_empty()) {
            ([step], None, true) => match step.op {
                Op::Const { dst, id } if dst == p.out => {
                    p.consts.get(id as usize).map(Const::variable)
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub fn program(&self) -> &Program {
        &self.program
    }

    pub fn without_kernel(&self) -> Self {
        let mut program = self.clone();
        program.kernel = OnceLock::from(None);
        program
    }

    pub fn try_kernel(&self, scope: &Scope, context: &EvaluationContext) -> Option<Variable> {
        self.kernel()?.run(scope, context)
    }

    pub fn has_kernel(&self) -> bool {
        self.kernel().is_some()
    }

    fn kernel(&self) -> Option<&Kernel> {
        self.kernel.get_or_init(|| self.build_kernel()).as_deref()
    }

    fn build_kernel(&self) -> Option<Arc<Kernel>> {
        if self.program.isolated {
            return None;
        }
        let bump = Bump::new();
        let mut lexer = Lexer::new();
        match &self.source {
            Source::Single(source) => {
                let tokens = lexer.tokenize(&bump, source).ok()?;
                let parser = Parser::try_new(&tokens, &bump).ok()?;
                let parsed = match self.kind {
                    ExpressionKind::Standard => parser.standard().parse(),
                    ExpressionKind::Unary => parser.unary().parse(),
                };
                parsed.error().ok()?;
                Kernel::compile(parsed.root, self.hints.as_deref(), &self.program).map(Arc::new)
            }
            Source::Many(entries, chain) => {
                let mut roots = Vec::with_capacity(entries.len());
                for (key, source) in entries.iter() {
                    let tokens = lexer.tokenize(&bump, source).ok()?;
                    let parsed = Parser::try_new(&tokens, &bump).ok()?.standard().parse();
                    parsed.error().ok()?;
                    roots.push((key.as_str(), parsed.root));
                }
                Kernel::compile_many(&roots, *chain, self.hints.as_deref(), &self.program)
                    .map(Arc::new)
            }
            Source::Cells(_) | Source::Fused(_) => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct LaneRunner {
    frames: Vec<Frame<Word>>,
    wide: Vec<Frame<Mask>>,
    rows: Vec<u32>,
    scopes: Vec<Scope>,
}

impl LaneRunner {
    pub fn new() -> Self {
        Self::default()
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
        if let Some(value) = program.kernel().and_then(|k| k.run(scope, context)) {
            return Ok(value);
        }
        let p = &program.program;
        self.frames(p);
        let roots = std::slice::from_ref(scope);
        let mut ctx = Context::new(p, roots, context);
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
        if let Some(kernel) = program.kernel() {
            return self.evaluate_kernel(program, context, kernel, scopes, sink);
        }
        let p = &program.program;
        self.frames(p);
        for (start, n) in Executor::blocks(scopes.len(), Word::LANES, p.draws, context, |i| i) {
            let roots = &scopes[start..start + n];
            self.rows.clear();
            self.rows.extend(0..n as u32);
            let mut ctx = Context::new(p, roots, context);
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

    fn evaluate_kernel(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        kernel: &Kernel,
        scopes: &[Scope],
        mut sink: impl FnMut(usize, Result<Variable, IsolateError>),
    ) {
        let p = &program.program;
        let mut values: Vec<Option<Variable>> = Vec::with_capacity(Word::LANES);
        let mut misses = 0usize;
        for (chunk, roots) in scopes.chunks(Word::LANES).enumerate() {
            let start = chunk * Word::LANES;
            values.clear();
            self.rows.clear();
            match misses * 4 > start.max(Word::LANES) {
                true => self.rows.extend(0..roots.len() as u32),
                false => {
                    for (lane, scope) in roots.iter().enumerate() {
                        let value = kernel.run(scope, context);
                        if value.is_none() {
                            self.rows.push(lane as u32);
                        }
                        values.push(value);
                    }
                    misses += self.rows.len();
                }
            }
            if self.rows.is_empty() {
                for (lane, value) in values.drain(..).enumerate() {
                    sink(start + lane, Ok(value.unwrap_or_default()));
                }
                continue;
            }
            values.resize(roots.len(), None);
            self.frames(p);
            let mut ctx = Context::new(p, roots, context);
            ctx.first = start;
            Executor::run(p, &mut self.frames, &mut ctx, &self.rows);
            let frame = &mut self.frames[0];
            let mut slow = 0usize;
            for (lane, value) in values.drain(..).enumerate() {
                let result = match value {
                    Some(value) => Ok(value),
                    None => {
                        slow += 1;
                        frame
                            .take_result(p, slow - 1)
                            .map_err(|source| IsolateError::VMError { source })
                    }
                };
                sink(start + lane, result);
            }
        }
    }

    const SMALL: usize = 4;

    pub fn evaluate_many(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        mask: Option<&[bool]>,
        mut sink: impl FnMut(usize, Option<Result<Vec<Variable>, (usize, IsolateError)>>),
    ) {
        let Some(kernel) = program.kernel() else {
            return self.evaluate_many_lane(program, context, scopes, mask, sink);
        };
        let wanted = |row: usize| mask.is_none_or(|m| m.get(row).copied().unwrap_or(false));
        let mut values: Vec<Option<kernel::Values>> = Vec::with_capacity(scopes.len());
        let mut slow = vec![false; scopes.len()];
        let (mut tried, mut misses) = (0usize, 0usize);
        for (row, scope) in scopes.iter().enumerate() {
            if !wanted(row) {
                values.push(None);
                continue;
            }
            let value = match tried >= Word::LANES && misses * 4 > tried {
                true => None,
                false => {
                    tried += 1;
                    kernel.run_all(scope, row, None, &[], context)
                }
            };
            if value.is_none() {
                misses += 1;
                slow[row] = true;
            }
            values.push(value);
        }
        let mut lane: Vec<Option<Result<Vec<Variable>, (usize, IsolateError)>>> = Vec::new();
        if slow.iter().any(|s| *s) {
            lane.resize_with(scopes.len(), || None);
            self.evaluate_many_lane(program, context, scopes, Some(&slow), |row, result| {
                if let Some(slot) = lane.get_mut(row) {
                    *slot = result;
                }
            });
        }
        for (row, value) in values.into_iter().enumerate() {
            match (value, wanted(row)) {
                (_, false) => sink(row, None),
                (Some(value), true) => sink(row, Some(Ok(value.into_vec()))),
                (None, true) => sink(row, lane.get_mut(row).and_then(Option::take)),
            }
        }
    }

    fn kernel_rows(
        kernel: &Kernel,
        context: &EvaluationContext,
        scopes: &[Scope],
        columns: &Columns,
        bound: &[Binding],
        subset: Option<&[usize]>,
    ) -> Option<smallvec::SmallVec<[(usize, kernel::Values); 2]>> {
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        (0..total)
            .map(|at| {
                let row = subset.map_or(at, |list| list[at]);
                let scope = scopes.get(row)?;
                kernel
                    .run_all(scope, row, Some(columns), bound, context)
                    .map(|values| (row, values))
            })
            .collect()
    }

    fn evaluate_many_lane(
        &mut self,
        program: &LaneProgram,
        context: &EvaluationContext,
        scopes: &[Scope],
        mask: Option<&[bool]>,
        mut sink: impl FnMut(usize, Option<Result<Vec<Variable>, (usize, IsolateError)>>),
    ) {
        let p = &program.program;
        self.frames(p);
        for (start, n) in Executor::blocks(scopes.len(), Word::LANES, p.draws, context, |i| i) {
            let roots = &scopes[start..start + n];
            self.rows.clear();
            self.rows.extend(0..roots.len() as u32);
            let mut ctx = Context::new(p, roots, context);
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
        let p = &program.program;
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        if let (true, Some(kernel)) = (total <= Self::SMALL, program.kernel()) {
            let bound = kernel.bind(bind);
            if let Some(rows) = Self::kernel_rows(kernel, context, scopes, columns, &bound, subset)
            {
                let many = !p.outputs.is_empty();
                for (row, mut values) in rows {
                    let values = match many {
                        true => values.into_vec(),
                        false => values.pop().into_iter().collect(),
                    };
                    sink(row, Ok(values));
                }
                return;
            }
        }
        let bound: Vec<Binding> = p
            .site_keys
            .iter()
            .map(|k| match (p.writes_env, k.as_deref()) {
                (true, _) | (_, None) => Binding::Row,
                (false, Some(k)) => bind(k),
            })
            .collect();
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        match total <= Word::LANES {
            true => {
                self.frames(p);
                self.frames.iter_mut().for_each(Frame::forget);
                let (frames, rows) = (&mut self.frames, &mut self.rows);
                Self::bound_blocks(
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
                    p, context, frames, rows, scopes, columns, &bound, subset, LANES, &mut sink,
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
        let p = &program.program;
        let bound: Vec<Binding> = p
            .site_keys
            .iter()
            .map(|k| match (p.writes_env, k.as_deref()) {
                (true, _) | (_, None) => Binding::Row,
                (false, Some(k)) => bind(k),
            })
            .collect();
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
        mut failure: impl FnMut(usize, usize, Fault),
    ) {
        let p = &program.program;
        let total = subset.map_or(scopes.len(), <[usize]>::len);
        let regs: smallvec::SmallVec<[Reg; 4]> = match p.outputs.is_empty() {
            true => smallvec::smallvec![p.out],
            false => p.outputs.iter().copied().collect(),
        };
        let listed = p.layout.is_some() || regs.iter().any(|r| p.kinds[*r as usize] == Kind::List);
        if let (true, false, Some(kernel)) = (total <= Self::SMALL, listed, program.kernel()) {
            let kbound = kernel.bind_sites(bound);
            if let Some(rows) = Self::kernel_rows(kernel, context, scopes, columns, &kbound, subset)
            {
                outs.resize_with(regs.len(), Output::new);
                for (reg, out) in regs.iter().zip(outs.iter_mut()) {
                    out.reset(p.kinds[*reg as usize], total);
                }
                for (at, (_, values)) in rows.into_iter().enumerate() {
                    let skip = values.len().saturating_sub(regs.len());
                    for (out, value) in outs.iter_mut().zip(values.into_iter().skip(skip)) {
                        out.put(at, value);
                    }
                }
                return;
            }
        }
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
                    p,
                    context,
                    frames,
                    rows,
                    scopes,
                    columns,
                    bound,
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
                    p, context, frames, rows, scopes, columns, bound, subset, LANES, outs,
                    &mut sink,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn export_blocks<M: LaneSet>(
        p: &Program,
        context: &EvaluationContext,
        frames: &mut [Frame<M>],
        rows: &mut Vec<u32>,
        scopes: &[Scope],
        columns: &Columns,
        bound: &[Binding],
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
            let mut ctx = Context::columnar(p, roots, columns, bound, base, context);
            Executor::run(p, frames, &mut ctx, rows);
            let Some(frame) = frames.first_mut() else {
                return;
            };
            frame.export_outputs(p, outs, start, n, &mut *sink);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bound_blocks<M: LaneSet>(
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
            let mut ctx = Context::columnar(p, roots, columns, bound, base, context);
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
        let p = &program.program;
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
        let p = &program.program;
        match &p.layout {
            Some(layout) => out.reset_layout(layout, &p.kinds, columns.rows),
            None => out.reset(p.kinds[p.out as usize], columns.rows),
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
        let p = &program.program;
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
        let bound: Vec<Binding> = p
            .site_keys
            .iter()
            .map(|k| match (p.writes_env, k.as_deref()) {
                (true, _) | (_, None) => Binding::Row,
                (false, Some(k)) => columns.bind(k),
            })
            .collect();
        let rows = p.needs_rows(&bound);
        let roots = match rows {
            true => p.row_roots(&bound),
            false => None,
        };
        self.wide.iter_mut().for_each(Frame::forget);
        for (start, n) in Executor::blocks(columns.rows, LANES, p.draws, context, |i| i) {
            self.rows.clear();
            self.rows.extend(0..n as u32);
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
            Executor::run(p, &mut self.wide, &mut ctx, &self.rows);
            chunk(&mut self.wide[0], start, n);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Backend {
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
        let programs = match kind {
            ExpressionKind::Standard => &mut self.standard,
            ExpressionKind::Unary => &mut self.unary,
        };
        if !programs.contains_key(source) {
            let program = LaneProgram::compile(source, kind)?;
            programs.insert(source.to_string(), program);
        }
        let program = &programs[source];
        let mut runner = Self::RUNNER.take();
        let result = runner.evaluate_one(program, context, scope);
        Self::RUNNER.set(runner);
        result
    }
}
