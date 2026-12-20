//! Select instructions from a resolved Lane plan. A builder owns the
//! physical registers and instruction stream of one closure or root.
mod optimize;
mod registers;

use super::plan::{Exports, Expr, Id, Link, Mode, Plan, Stages, Tree};
use crate::compiler::{Compare, CompilerError, FetchFastTarget};
use crate::context::Site;
use crate::functions::registry::FunctionRegistry;
use crate::functions::{ClosureFunction, FunctionKind, InternalFunction, MethodRegistry};
use crate::lane::effect::Effect;
use crate::lane::ops::Ops;
use crate::lane::program::{
    Binary, ClosureOp, Const, Input, Kind, Layout, Load, LoadCall, MaskId, NumCmp, NumOp,
    ObjectKey, Op, Operand, Program, RecordQuery, Reg, RootBinding, Step, Subject, SwitchOp,
};
use crate::lexer::{ArithmeticOperator, ComparisonOperator, LogicalOperator, Operator};
use crate::parser::Node;
use crate::variable::VariableType;
use registers::Registers;
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::sync::Arc;
use zen_types::path::DotPath;

type Result<T> = std::result::Result<T, CompilerError>;

#[derive(Default)]
struct Builder {
    program: Program,
    registers: Registers,
    mask: MaskId,
    imports: Vec<(Reg, Reg)>,
    element_key: Option<String>,
}

impl Builder {
    fn seal(mut self) -> Program {
        self.registers.finish(&mut self.program);
        self.program
    }

    fn mask(&mut self) -> MaskId {
        self.program.masks += 1;
        self.program.masks
    }

    fn emit(&mut self, op: Op) {
        self.program.steps.push(Step {
            mask: self.mask,
            op,
        });
    }
}

pub type Hints = ahash::HashMap<String, Kind>;

#[derive(PartialEq)]
enum Shared<'a> {
    Env(&'a str),
    Path(String),
    Eq {
        not: bool,
        key: String,
        text: Arc<str>,
    },
    Call(Id),
}

impl Shared<'_> {
    fn reads_dollar(&self) -> bool {
        matches!(self, Self::Env("$")) || matches!(self, Self::Path(k) if k.starts_with('$'))
    }
}

pub struct LaneCompiler<'a> {
    stack: SmallVec<[Builder; 1]>,
    writes_env: bool,
    shared_writes: bool,
    hints: Option<&'a Hints>,
    tree: &'a Tree,
    keys: Vec<String>,
    site_keys: Vec<Option<String>>,
    sources: Vec<(String, u32)>,
    shared: Option<Vec<(Shared<'a>, Reg)>>,
    exports: Exports,
    roots: RootBinding,
    outputs: Vec<Reg>,
    folding: bool,
    label: u64,
}

impl<'a> LaneCompiler<'a> {
    fn new(tree: &'a Tree, hints: Option<&'a Hints>, folding: bool) -> Self {
        Self {
            stack: smallvec::smallvec![Builder::default()],
            writes_env: false,
            shared_writes: false,
            hints,
            tree,
            keys: Vec::new(),
            site_keys: Vec::new(),
            sources: Vec::new(),
            shared: None,
            exports: Exports::None,
            roots: RootBinding::Scope,
            outputs: Vec::new(),
            folding,
            label: 0,
        }
    }

    pub fn compile(root: &Node) -> Result<Program> {
        Self::compile_with(root, None)
    }

    pub fn compile_with(root: &Node, hints: Option<&Hints>) -> Result<Program> {
        Plan::compile_node(root, hints)
    }

    pub fn compile_many(
        roots: &[(&str, &Node)],
        chain: bool,
        hints: Option<&Hints>,
    ) -> Result<Program> {
        Plan::entries(Mode::Outputs { chain }, roots, &[])?.lower(hints)
    }

    pub fn compile_isolated(
        roots: &[(&str, &Node)],
        hints: Option<&Hints>,
        labels: &[u64],
    ) -> Result<Program> {
        Plan::entries(Mode::Cells, roots, labels)?.lower(hints)
    }

    pub fn compile_named(roots: &[(&str, &Node)], hints: Option<&Hints>) -> Result<Program> {
        Plan::entries(Mode::Named { isolated: false }, roots, &[])?.lower(hints)
    }

    pub(super) fn build(
        tree: &'a Tree,
        root: Id,
        hints: Option<&'a Hints>,
        folding: bool,
        label: u64,
        binding: RootBinding,
    ) -> Result<Program> {
        let mut compiler = Self::new(tree, hints, folding);
        compiler.roots = binding;
        compiler.label = label;
        let (out, layout) = match compiler.shaped(root) {
            true => {
                let layout = compiler.layout(root, &mut Vec::new())?;
                (Reg::default(), Some(layout))
            }
            false => (compiler.node(root)?, None),
        };
        let mut builder = compiler.stack.pop().unwrap_or_default();
        builder.program.roots = binding;
        builder.program.out = out;
        builder.program.layout = layout;
        builder.program.writes_env = compiler.writes_env;
        builder.program.shared_writes = compiler.shared_writes;
        let mut program = builder.seal();
        program.keys = compiler.keys;
        let sites = compiler.site_keys.len() as u32;
        program.site_keys = compiler.site_keys;
        program.finish(sites);
        Ok(program)
    }

    fn shaped(&self, node: Id) -> bool {
        match &self.tree[node] {
            Expr::Array(_) => true,
            Expr::Object(pairs) => {
                let keys: Vec<&str> = pairs
                    .iter()
                    .filter_map(|(k, _)| match &self.tree[*k] {
                        Expr::String(k) => Some(k.as_ref()),
                        _ => None,
                    })
                    .collect();
                keys.len() == pairs.len()
                    && keys.iter().enumerate().all(|(i, k)| !keys[..i].contains(k))
            }
            _ => false,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn layout(&mut self, node: Id, used: &mut Vec<Reg>) -> Result<Layout> {
        if !self.shaped(node) {
            let reg = self.node(node)?;
            let reg = match !self.top().registers.retained(reg) && used.contains(&reg) {
                true => {
                    let kind = self.top().registers.kind(reg);
                    let copy = self.top().registers.fresh(kind);
                    self.emit(Op::Move {
                        dst: copy,
                        src: reg,
                    });
                    copy
                }
                false => reg,
            };
            used.push(reg);
            return Ok(Layout::Value(reg));
        }
        match &self.tree[node] {
            Expr::Array(items) => Ok(Layout::List(
                items
                    .iter()
                    .map(|n| self.layout(*n, used))
                    .collect::<Result<Vec<_>>>()?
                    .into(),
            )),
            Expr::Object(pairs) => {
                let mut fields = Vec::with_capacity(pairs.len());
                for (key, value) in pairs.iter() {
                    let Expr::String(key) = &self.tree[*key] else {
                        return Err(CompilerError::UnexpectedErrorNode);
                    };
                    fields.push((key.clone(), self.layout(*value, used)?));
                }
                Ok(Layout::Struct(fields.into()))
            }
            _ => Err(CompilerError::UnexpectedErrorNode),
        }
    }

    pub(super) fn stages(
        tree: &'a Tree,
        roots: &'a [(Box<str>, Id)],
        stages: Stages,
        hints: Option<&'a Hints>,
        labels: &[u64],
        binding: RootBinding,
    ) -> Result<Program> {
        let stages = if stages.exports == Exports::Snapshots && binding == RootBinding::Scope {
            stages.dynamic()
        } else {
            stages
        };
        match Self::compile_entries(tree, roots, stages, hints, labels, binding) {
            Err(CompilerError::UnexpectedErrorNode) if stages.exports == Exports::Dollar => {
                Self::compile_entries(tree, roots, stages.dynamic(), hints, labels, binding)
            }
            other => other,
        }
    }

    fn compile_entries(
        tree: &'a Tree,
        roots: &'a [(Box<str>, Id)],
        stages: Stages,
        hints: Option<&'a Hints>,
        labels: &[u64],
        binding: RootBinding,
    ) -> Result<Program> {
        let dynamic = matches!(stages.exports, Exports::DynamicDollar | Exports::Object);
        let mut compiler = Self::new(tree, hints, false);
        compiler.roots = binding;
        compiler.writes_env = dynamic;
        compiler.shared = (!stages.private_locals).then(Vec::new);
        compiler.exports = stages.exports;
        compiler.outputs.reserve(roots.len());
        for (index, (key, root)) in roots.iter().enumerate() {
            compiler.emit(Op::Stage {
                index: index as u32,
            });
            if index > 0 && compiler.writes_env && stages.private_locals {
                compiler.emit(Op::Rewind);
            }
            compiler.label = labels.get(index).copied().unwrap_or(0);
            let out = compiler.node(*root)?;
            if stages.exports == Exports::Named && compiler.writes_env {
                return Err(CompilerError::UnexpectedErrorNode);
            }
            let out = match compiler.top().registers.retained(out) {
                true => {
                    let kind = compiler.top().registers.kind(out);
                    let copy = compiler.alloc_kind(kind);
                    compiler.emit(Op::Move {
                        dst: copy,
                        src: out,
                    });
                    copy
                }
                false => out,
            };
            compiler.top().registers.retain(out);
            compiler.outputs.push(out);
            if let Some(retire) = tree.retire.get(index) {
                for &stage in retire {
                    let reg = compiler.outputs[stage];
                    compiler.top().registers.retire(reg);
                }
            }
            let snapshot = root.effects.snapshot(stages.exports);
            if !dynamic && snapshot {
                compiler.emit(Op::Snapshot { value: out });
            } else if dynamic {
                // Only a descendant written AFTER its parent can change an
                // earlier value. Reads cached before that write may be stale.
                let through_parent = roots[..index]
                    .iter()
                    .any(|(parent, _)| DotPath::under(key, parent));
                compiler.shared_writes |= through_parent;
                // Export the object built in source order. Replaying the
                // writes after evaluation could undo a later alias write.
                let object = (stages.exports == Exports::Object && index + 1 == roots.len())
                    .then(|| compiler.top().registers.pin(Kind::Dyn));
                compiler.outputs.extend(object);
                compiler.emit(Op::DollarInsert {
                    object,
                    key: Arc::from(key.as_ref()),
                    value: out,
                    copy: snapshot,
                });
                if let Some(shared) = compiler.shared.as_mut() {
                    shared.retain(|(k, _)| !through_parent && !k.reads_dollar());
                }
            }
        }
        if let Some(exports) = &tree.exports {
            let mut keep = exports.iter();
            compiler.outputs.retain(|_| *keep.next().unwrap());
        }
        if compiler.outputs.is_empty() {
            let out = compiler.constant(Const::Null);
            compiler.outputs.push(out);
        }
        let mut builder = compiler.stack.pop().unwrap_or_default();
        builder.program.roots = binding;
        builder.program.out = compiler.outputs.last().copied().unwrap_or_default();
        builder.program.outputs = compiler.outputs;
        builder.program.writes_env = compiler.writes_env;
        builder.program.shared_writes = compiler.shared_writes;
        builder.program.chain = dynamic;
        builder.program.assembled = stages.exports == Exports::Object;
        builder.program.isolated = stages.isolated;
        builder.program.observe_prefix = tree.observe_prefix;
        let mut program = builder.seal();
        program.keys = compiler.keys;
        let sites = compiler.site_keys.len() as u32;
        program.site_keys = compiler.site_keys;
        program.finish(sites);
        Ok(program)
    }

    fn linked(&self, node: Id) -> Option<&'a Link> {
        match self.exports {
            Exports::Named | Exports::Dollar => self.tree.link(node),
            _ => None,
        }
    }

    fn output_read(&mut self, link: &Link) -> Result<Reg> {
        let (stage, fields) = match link {
            Link::Missing => return Ok(self.constant(Const::Null)),
            Link::Unresolved => return Err(CompilerError::UnexpectedErrorNode),
            Link::Output { stage, fields } => (*stage, fields),
        };
        if self.exports == Exports::Named && self.stack.len() != 1 {
            return Err(CompilerError::UnexpectedErrorNode);
        }
        let mut reg = self.imported(0, self.outputs[stage]);
        for key in fields {
            let site = self.site(None);
            let dst = self.alloc();
            self.emit(Op::Field {
                dst,
                src: reg,
                key: key.clone(),
                site,
                nested: false,
            });
            reg = dst;
        }
        if fields.is_empty() && self.exports == Exports::Dollar {
            let kind = self.kind(reg);
            let dst = self.alloc_kind(kind);
            self.emit(Op::Move { dst, src: reg });
            reg = dst;
        }
        Ok(reg)
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn dollar_rooted(&self, node: Id) -> bool {
        match &self.tree[node] {
            Expr::Member { node, .. } => self.dollar_rooted(*node),
            Expr::Identifier(v) => v.as_ref() == "$",
            _ => false,
        }
    }

    fn cached_load(&self, key: &Option<Shared<'a>>) -> Option<Reg> {
        let key = key.as_ref()?;
        if self.stack.len() != 1 {
            return None;
        }
        let shared = self.shared.as_ref()?;
        shared
            .iter()
            .find(|(k, _)| match (k, key) {
                (Shared::Call(a), Shared::Call(b)) => self.tree.same_call(*a, *b),
                _ => k == key,
            })
            .map(|(_, r)| *r)
    }

    fn remember_load(&mut self, key: Option<Shared<'a>>, reg: Reg) {
        if self.stack.len() != 1 || self.top().mask != 0 {
            return;
        }
        let (Some(key), true) = (key, self.shared.is_some()) else {
            return;
        };
        self.top().registers.retain(reg);
        if let Some(shared) = self.shared.as_mut() {
            shared.push((key, reg));
        }
    }

    fn top(&mut self) -> &mut Builder {
        let last = self.stack.len() - 1;
        &mut self.stack[last]
    }

    fn alloc(&mut self) -> Reg {
        self.top().registers.alloc(Kind::Dyn)
    }

    fn site(&mut self, key: Option<String>) -> u32 {
        self.site_keys.push(key);
        (self.site_keys.len() - 1) as u32
    }

    fn source_site(&mut self, key: Option<String>) -> u32 {
        if self.shared.is_none() {
            return self.site(key);
        }
        let Some(key) = key else {
            return self.site(None);
        };
        if let Some((_, site)) = self.sources.iter().find(|(k, _)| *k == key) {
            return *site;
        }
        let site = self.site(Some(key.clone()));
        self.sources.push((key, site));
        site
    }

    fn indexed(
        &mut self,
        path: Box<[FetchFastTarget]>,
        at: usize,
        key: String,
        known: Option<Kind>,
    ) -> Reg {
        let hint = match &path[at + 1..] {
            [] => self.hint_key(format!("{key}[]")),
            [FetchFastTarget::String(field)] if DotPath::plain(field) => {
                self.hint_key(format!("{key}[].{field}"))
            }
            _ => Kind::Dyn,
        };
        let dst = self.alloc_kind(known.unwrap_or(hint));
        let site = self.site(Some(key));
        self.emit(Op::Indexed {
            dst,
            site,
            path,
            at,
        });
        dst
    }

    fn loaded(&mut self, path: Box<[FetchFastTarget]>, known: Option<Kind>) -> Reg {
        let key = match self.input_prefix(&path) {
            Some((prefix, at)) if at < path.len() => return self.indexed(path, at, prefix, known),
            Some((key, _)) => Some(key),
            None => None,
        };
        let share = self
            .shared
            .as_ref()
            .filter(|_| !matches!(path.first(), Some(FetchFastTarget::Root)))
            .and_then(|_| key.clone())
            .map(Shared::Path);
        if let Some(reg) = self.cached_load(&share) {
            return reg;
        }
        let hint = self.path_hint(&path, key.as_deref());
        let dst = self.alloc_kind(known.unwrap_or(hint));
        let site = self.site(key);
        self.emit(Op::Path { dst, path, site });
        self.remember_load(share, dst);
        dst
    }

    fn path_key(path: &[FetchFastTarget]) -> Option<String> {
        let (key, end) = Self::path_prefix(path)?;
        (end == path.len()).then_some(key)
    }

    // The site addresses the record field. Preserve the original path
    // for scopes where a local shadows an environment name, or a bare
    // name faults on a scalar while a root property yields null.
    fn input_prefix(&self, path: &[FetchFastTarget]) -> Option<(String, usize)> {
        match path {
            [FetchFastTarget::Root, FetchFastTarget::String(head), ..]
                if self.roots == RootBinding::Record && super::plan::record_key(head) =>
            {
                let (key, end) = Self::path_prefix(&path[1..])?;
                (!key.contains("[]")).then_some((key, end + 1))
            }
            _ => Self::path_prefix(path),
        }
    }

    fn path_prefix(path: &[FetchFastTarget]) -> Option<(String, usize)> {
        let mut key = String::new();
        for (i, p) in path.iter().enumerate() {
            match p {
                FetchFastTarget::Begin => {}
                FetchFastTarget::Number(_) => return (!key.is_empty()).then_some((key, i)),
                FetchFastTarget::String(s) if !DotPath::plain(s) => return None,
                FetchFastTarget::String(s) => {
                    if !key.is_empty() {
                        key.push('.');
                    }
                    key.push_str(s);
                }
                _ => return None,
            }
        }
        (!key.is_empty()).then_some((key, path.len()))
    }

    fn alloc_kind(&mut self, kind: Kind) -> Reg {
        self.top().registers.alloc(kind)
    }

    fn kind(&mut self, r: Reg) -> Kind {
        self.top().registers.kind(r)
    }

    fn path_hint(&mut self, path: &[FetchFastTarget], site_key: Option<&str>) -> Kind {
        if let Some(key) = site_key {
            return self.hint_key(key.to_owned());
        }
        let mut key = String::new();
        for p in path {
            match p {
                FetchFastTarget::Begin => {}
                FetchFastTarget::String(s) => {
                    if !key.is_empty() {
                        key.push('.');
                    }
                    key.push_str(s);
                }
                _ => return Kind::Dyn,
            }
        }
        self.hint_key(key)
    }

    fn hint_key(&mut self, key: String) -> Kind {
        let kind = self
            .hints
            .and_then(|h| h.get(&key).copied())
            .unwrap_or(Kind::Dyn);
        if !self.keys.contains(&key) {
            self.keys.push(key);
        }
        kind
    }

    fn returns(t: &VariableType) -> Kind {
        match t {
            VariableType::Number => Kind::Num,
            VariableType::Bool => Kind::Bool,
            VariableType::String => Kind::Str,
            VariableType::Date => Kind::Date,
            _ => Kind::Dyn,
        }
    }

    fn pointer_key(&self, depth: u32) -> Option<String> {
        let level = self.stack.len() - 1;
        let target = level.checked_sub(depth as usize).filter(|t| *t >= 1)?;
        self.stack[target].element_key.clone()
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn node_key(&self, node: Id) -> Option<String> {
        match &self.tree[node] {
            Expr::Identifier(name)
                if name.as_ref() == "$"
                    && self.exports == Exports::Dollar
                    && !self.outputs.is_empty() =>
            {
                None
            }
            Expr::Identifier(v) => Some(v.to_string()),
            Expr::Pointer(depth) => self.pointer_key(*depth),
            Expr::Parenthesized(inner) => self.node_key(*inner),
            Expr::Member { node, property } => {
                let Expr::String(p) = &self.tree[*property] else {
                    return None;
                };
                if !DotPath::plain(p) {
                    return None;
                }
                if self.roots == RootBinding::Record && matches!(self.tree[*node], Expr::Root) {
                    return super::plan::record_key(p).then(|| p.to_string());
                }
                self.node_key(*node).map(|k| format!("{k}.{p}"))
            }
            Expr::FunctionCall {
                kind: FunctionKind::Closure(ClosureFunction::Filter),
                arguments,
                ..
            } => arguments.first().and_then(|list| self.node_key(*list)),
            _ => None,
        }
    }

    fn release(&mut self, r: Reg) {
        self.top().registers.release(r)
    }

    fn release_all(&mut self, regs: &[Reg]) {
        regs.iter().for_each(|r| self.release(*r));
    }

    fn emit(&mut self, op: Op) {
        self.top().emit(op)
    }

    fn under<T>(&mut self, mask: MaskId, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let saved = std::mem::replace(&mut self.top().mask, mask);
        let out = f(self);
        self.top().mask = saved;
        out
    }

    fn const_id(&mut self, value: Const) -> u32 {
        let consts = &mut self.top().program.consts;
        match consts.iter().position(|c| c.same(&value)) {
            Some(i) => i as u32,
            None => {
                consts.push(value);
                (consts.len() - 1) as u32
            }
        }
    }

    fn constant(&mut self, value: Const) -> Reg {
        let null = value.kind().is_none();
        let kind = value.kind().unwrap_or(Kind::Dyn);
        let id = self.const_id(value);
        let dst = match kind {
            Kind::Str | Kind::Dyn => self.top().registers.pin(kind),
            _ => self.alloc_kind(kind),
        };
        if null {
            self.top().registers.mark_null(dst);
        }
        self.emit(Op::Const { dst, id });
        dst
    }

    fn load_of(&self, node: Id) -> Option<(Load, Option<String>)> {
        if self.exports == Exports::Dollar && self.dollar_rooted(node) {
            return None;
        }
        if self.linked(node).is_some() {
            return None;
        }
        match &self.tree[node] {
            Expr::Identifier(v) => Some((Load::Env(v.clone()), Some(v.to_string()))),
            Expr::Member { .. } => self
                .member_fast(node)
                .filter(|p| {
                    (self.roots == RootBinding::Record
                        || !matches!(p.first(), Some(FetchFastTarget::Root)))
                        && !p.iter().any(|t| matches!(t, FetchFastTarget::Number(_)))
                })
                .map(|p| {
                    let key = self.input_prefix(&p).map(|(key, _)| key);
                    (Load::Path(p.into()), key)
                }),
            _ => None,
        }
    }

    fn fail(&mut self, error: crate::vm::VMError) -> Reg {
        let dst = self.alloc();
        self.emit(Op::Fail { error });
        dst
    }

    fn unary(&mut self, a: Reg, kind: Kind, make: impl FnOnce(Reg, Reg) -> Op) -> Reg {
        self.release(a);
        let dst = self.alloc_kind(kind);
        self.emit(make(dst, a));
        dst
    }

    fn result_kind(op: Binary) -> Kind {
        match op {
            Binary::Add => Kind::Dyn,
            Binary::Subtract
            | Binary::Multiply
            | Binary::Divide
            | Binary::Modulo
            | Binary::Exponent => Kind::Num,
            Binary::Equal | Binary::In | Binary::Compare(_) => Kind::Bool,
        }
    }

    fn binary(&mut self, op: Binary, a: Reg, b: Reg) -> Reg {
        self.release(a);
        self.release(b);
        let dst = self.alloc_kind(Self::result_kind(op));
        self.emit(Op::Binary { dst, op, a, b });
        dst
    }

    fn num_operand(&mut self, node: Id) -> Result<Operand> {
        match self.tree.number(node) {
            Some(n) => Ok(Operand::Num(n)),
            None => Ok(Operand::Reg(self.node(node)?)),
        }
    }

    fn numeric(&mut self, o: Operand) -> bool {
        match o {
            Operand::Num(_) => true,
            Operand::Reg(r) => self.kind(r) == Kind::Num,
        }
    }

    fn materialize(&mut self, o: Operand) -> Reg {
        match o {
            Operand::Reg(r) => r,
            Operand::Num(n) => self.constant(Const::Number(n)),
        }
    }

    fn release_operand(&mut self, o: Operand) {
        if let Operand::Reg(r) = o {
            self.release(r);
        }
    }

    fn typed_binary(&mut self, op: Binary, left: Id, right: Id) -> Result<Reg> {
        let num = match op {
            Binary::Add => Some(NumOp::Add),
            Binary::Subtract => Some(NumOp::Subtract),
            Binary::Multiply => Some(NumOp::Multiply),
            Binary::Divide => Some(NumOp::Divide),
            Binary::Modulo => Some(NumOp::Modulo),
            _ => None,
        };
        let cmp = match op {
            Binary::Compare(c) => Some(NumCmp::Order(c)),
            Binary::Equal => Some(NumCmp::Equal),
            _ => None,
        };

        if let (
            Binary::In,
            Expr::Interval {
                left: lo,
                right: hi,
                left_bracket,
                right_bracket,
            },
        ) = (op, &self.tree[right])
        {
            if let (Some(lo), Some(hi)) = (self.tree.number(*lo), self.tree.number(*hi)) {
                let a = self.node(left)?;
                self.release(a);
                let dst = self.alloc_kind(Kind::Bool);
                self.emit(Op::InRange {
                    dst,
                    a,
                    lo,
                    hi,
                    left: *left_bracket,
                    right: *right_bracket,
                });
                return Ok(dst);
            }
        }
        if let (Binary::In, Expr::Array(_)) = (op, &self.tree[right]) {
            if let Some(value) = self.tree.constant(right) {
                let a = self.node(left)?;
                let id = self.const_id(value);
                self.release(a);
                let dst = self.alloc_kind(Kind::Bool);
                self.emit(Op::InConst { dst, a, id });
                return Ok(dst);
            }
        }
        if op == Binary::In {
            if let Some((load, key)) = self.load_of(right) {
                let a = self.node(left)?;
                let site = self.site(key);
                self.release(a);
                let dst = self.alloc_kind(Kind::Bool);
                self.emit(Op::LoadIn { dst, a, load, site });
                return Ok(dst);
            }
        }
        if num.is_none() && cmp.is_none() {
            let a = self.node(left)?;
            let b = self.operand(op, right)?;
            return Ok(self.binary(op, a, b));
        }

        let a = self.num_operand(left)?;
        let b = self.num_operand(right)?;
        if let (Binary::Add, Operand::Reg(x), Operand::Reg(y)) = (op, a, b) {
            if self.kind(x) == Kind::Str && self.kind(y) == Kind::Str {
                self.release(x);
                self.release(y);
                let dst = self.alloc_kind(Kind::Str);
                self.emit(Op::Concat { dst, a: x, b: y });
                return Ok(dst);
            }
        }
        if self.numeric(a)
            && self.numeric(b)
            && !(matches!(a, Operand::Num(_)) && matches!(b, Operand::Num(_)))
        {
            self.release_operand(a);
            self.release_operand(b);
            return Ok(match (num, cmp) {
                (Some(op), _) => {
                    let dst = self.alloc_kind(Kind::Num);
                    self.emit(Op::Num { dst, op, a, b });
                    dst
                }
                (_, Some(op)) => {
                    let dst = self.alloc_kind(Kind::Bool);
                    self.emit(Op::Cmp { dst, op, a, b });
                    dst
                }
                _ => unreachable!(),
            });
        }

        let (a, b) = (self.materialize(a), self.materialize(b));
        Ok(self.binary(op, a, b))
    }

    fn compare_const(&mut self, left: Id, value: Const, not: bool) -> Result<Reg> {
        let fused = match value {
            Const::Null => self.record_input(left).and_then(|id| self.load_of(id)),
            Const::String(_) => self.load_of(left),
            _ => None,
        };
        match fused {
            Some((load, key)) => {
                let memo = match (&key, &value) {
                    (Some(key), Const::String(text))
                        if !key.starts_with('$') && !load.from_root() =>
                    {
                        Some(Shared::Eq {
                            not,
                            key: key.clone(),
                            text: text.clone(),
                        })
                    }
                    _ => None,
                };
                if let Some(reg) = self.cached_load(&memo) {
                    return Ok(reg);
                }
                let site = self.site(key);
                let dst = self.alloc_kind(Kind::Bool);
                let id = self.const_id(value);
                self.emit(Op::LoadEq {
                    dst,
                    load,
                    site,
                    id,
                    not,
                });
                self.remember_load(memo, dst);
                Ok(dst)
            }
            None => {
                let a = self.node(left)?;
                Ok(self.eq_const(a, value, not))
            }
        }
    }

    fn eq_const(&mut self, a: Reg, value: Const, not: bool) -> Reg {
        self.release(a);
        let dst = self.alloc_kind(Kind::Bool);
        let id = self.const_id(value.clone());
        self.emit(Op::EqConst {
            dst,
            a,
            value,
            id,
            not,
        });
        dst
    }

    fn imported(&mut self, from: usize, mut reg: Reg) -> Reg {
        for j in from + 1..self.stack.len() {
            let kind = self.stack[j - 1].registers.kind(reg);
            let builder = &mut self.stack[j];
            reg = match builder.imports.iter().find(|(p, _)| *p == reg) {
                Some((_, c)) => *c,
                None => {
                    let c = builder.registers.pin(kind);
                    builder.imports.push((reg, c));
                    c
                }
            };
        }
        reg
    }

    fn pointer(&mut self, depth: u32) -> Reg {
        let level = self.stack.len() - 1;
        let Some(target) = level.checked_sub(depth as usize).filter(|t| *t >= 1) else {
            return self.fail(Ops::error(
                "Pointer",
                format!("Scope depth {} out of bounds", depth),
            ));
        };

        self.imported(
            target,
            self.stack[target].program.element.unwrap_or_default(),
        )
    }

    fn member_fast(&self, node: Id) -> Option<Vec<FetchFastTarget>> {
        if self.linked(node).is_some() {
            return None;
        }
        self.tree.member_path(
            node,
            self.exports == Exports::Dollar && !self.outputs.is_empty(),
        )
    }

    fn arg(&mut self, node: Id) -> Result<Input> {
        Ok(match self.tree.literal(node) {
            Some(value) => Input::Const(self.const_id(value)),
            None => Input::Reg(self.node(node)?),
        })
    }

    fn release_args(&mut self, args: &[Input]) {
        for a in args {
            if let Input::Reg(r) = a {
                self.release(*r);
            }
        }
    }

    fn load_call(
        &mut self,
        kind: &FunctionKind,
        arguments: &[Id],
        query: Option<RecordQuery>,
    ) -> Option<Reg> {
        let (first, rest) = arguments.split_first()?;
        let literals: Vec<Const> = rest
            .iter()
            .map(|a| self.tree.literal(*a))
            .collect::<Option<_>>()?;
        let first = if query.is_some() {
            self.record_input(*first)?
        } else {
            *first
        };
        let (loaded, guarded) = self.tree.list_input(first);
        let (load, key) = self.load_of(loaded)?;
        let hint = match &load {
            Load::Env(name) => self.hint_key(name.to_string()),
            Load::Path(path) => self.path_hint(path, key.as_deref()),
        };
        let site = self.site(key);
        let args: Box<[u32]> = literals.into_iter().map(|c| self.const_id(c)).collect();
        let returns = FunctionRegistry::get_definition(kind)
            .map(|f| Self::returns(&f.return_type()))
            .unwrap_or(Kind::Dyn);
        let memo = self.top().program.memos;
        self.top().program.memos = memo.checked_add(1)?;
        let scratch = self.alloc_kind(first.kind.unwrap_or(hint));
        let dst = self.alloc_kind(returns);
        self.release(scratch);
        let call = Op::Call {
            dst,
            kind: kind.clone(),
            args: std::iter::once(Input::Reg(scratch))
                .chain(args.iter().map(|id| Input::Const(*id)))
                .collect(),
            draw: Site::default(),
        };
        self.emit(Op::LoadCall(Box::new(LoadCall {
            dst,
            load,
            site,
            kind: kind.clone(),
            query,
            args,
            guarded,
            memo,
            scratch,
            call,
        })));
        Some(dst)
    }

    // A dense record can never take the fallback. Keep the source private
    // to this call so sharing or exporting another load cannot expose a
    // skipped register. The ordinary path still evaluates the left operand
    // once and runs the right operand only under its original null mask.
    fn guarded_record(
        &mut self,
        kind: &FunctionKind,
        query: RecordQuery,
        arg: Id,
    ) -> Result<Option<Reg>> {
        let Some(input) = self.record_input(arg) else {
            return Ok(None);
        };
        let Expr::Binary {
            left,
            operator: Operator::Logical(LogicalOperator::NullishCoalescing),
            right,
        } = self.tree[input]
        else {
            return Ok(None);
        };
        let Some((load, Some(key))) = self.record_input(left).and_then(|id| self.load_of(id))
        else {
            return Ok(None);
        };
        let hint = self.hint_key(key.clone());
        let site = self.site(Some(key));
        let dst = self.alloc_kind(left.kind.unwrap_or(hint));
        let start = self.top().program.steps.len();
        let value = self.coalesced(dst, right)?;
        let out = self.call(kind.clone(), vec![Input::Reg(value)]);
        let body = self.top();
        let skip = body.program.steps.len() - start;
        body.program.steps.insert(
            start,
            Step {
                mask: body.mask,
                op: Op::GuardedRecord {
                    dst,
                    load,
                    site,
                    query,
                    out,
                    skip,
                },
            },
        );
        Ok(Some(out))
    }

    fn extreme(&mut self, kind: &FunctionKind, largest: bool, items: &[Id]) -> Result<Reg> {
        let operands = items
            .iter()
            .map(|n| self.num_operand(*n))
            .collect::<Result<Vec<_>>>()?;
        if operands.iter().all(|o| self.numeric(*o)) {
            operands.iter().for_each(|o| self.release_operand(*o));
            let dst = self.alloc_kind(Kind::Num);
            self.emit(Op::Extreme {
                dst,
                items: operands.into(),
                largest,
            });
            return Ok(dst);
        }
        let regs: Vec<Reg> = operands.into_iter().map(|o| self.materialize(o)).collect();
        self.release_all(&regs);
        let array = self.alloc();
        self.emit(Op::Array {
            dst: array,
            items: regs.into(),
        });
        Ok(self.call(kind.clone(), vec![Input::Reg(array)]))
    }

    fn call(&mut self, kind: FunctionKind, args: Vec<Input>) -> Reg {
        self.drawn(kind, args, Site::default())
    }

    fn drawn(&mut self, kind: FunctionKind, args: Vec<Input>, draw: Site) -> Reg {
        let listed = matches!(args.as_slice(), [Input::Reg(r)] if self.top().registers.kind(*r) == Kind::List);
        self.release_args(&args);
        let returns = match &kind {
            FunctionKind::Internal(InternalFunction::Max | InternalFunction::Min) if listed => {
                Kind::Num
            }
            _ => FunctionRegistry::get_definition(&kind)
                .map(|f| Self::returns(&f.return_type()))
                .unwrap_or(Kind::Dyn),
        };
        let dst = self.alloc_kind(returns);
        self.emit(Op::Call {
            dst,
            kind,
            args: args.into(),
            draw,
        });
        dst
    }

    fn unwrap(&self, mut node: Id) -> Id {
        while let Expr::Parenthesized(inner) = self.tree[node] {
            node = inner;
        }
        node
    }

    // Parentheses are transparent unless a linked result or a diagnostic
    // coordinate lives on that node. Leave such loads in their original IR.
    fn record_input(&self, mut node: Id) -> Option<Id> {
        loop {
            if self.tree.site(node).is_some() || self.linked(node).is_some() {
                return None;
            }
            match self.tree[node] {
                Expr::Parenthesized(inner) => node = inner,
                _ => return Some(node),
            }
        }
    }

    fn equality(&self, node: Id) -> Option<(Id, &'a str)> {
        let Expr::Binary {
            left,
            operator: Operator::Comparison(ComparisonOperator::Equal),
            right,
        } = self.tree[self.unwrap(node)]
        else {
            return None;
        };
        let subject = self.unwrap(left);
        match &self.tree[self.unwrap(right)] {
            Expr::String(text) => Some((subject, text)),
            Expr::Bool(true) => {
                let Expr::Binary {
                    left,
                    operator: Operator::Comparison(ComparisonOperator::Equal),
                    right,
                } = self.tree[subject]
                else {
                    return None;
                };
                let Expr::String(text) = &self.tree[self.unwrap(right)] else {
                    return None;
                };
                Some((self.unwrap(left), text))
            }
            _ => None,
        }
    }

    fn switch_arms(&self, node: Id) -> Option<(Id, Vec<(&'a str, Const)>, Const)> {
        let mut arms = Vec::new();
        let mut subject: Option<(Id, String)> = None;
        let mut current = node;
        let fallback = loop {
            match self.tree[self.unwrap(current)] {
                Expr::Conditional {
                    condition,
                    on_true,
                    on_false,
                } => {
                    let (target, text) = self.equality(condition)?;
                    let key = Self::path_key(&self.member_fast(target)?)?;
                    match &subject {
                        Some((_, k)) if *k != key => return None,
                        Some(_) => {}
                        None => subject = Some((target, key)),
                    }
                    arms.push((text, self.tree.literal(self.unwrap(on_true))?));
                    current = on_false;
                }
                _ => break self.tree.literal(self.unwrap(current))?,
            }
        };
        let (target, _) = subject?;
        (arms.len() >= 2).then_some((target, arms, fallback))
    }

    fn switch(&mut self, subject: Id, arms: Vec<(&str, Const)>, fallback: Const) -> Result<Reg> {
        let values = arms.iter().map(|(_, value)| value);
        let kind = Kind::shared(values.chain(std::iter::once(&fallback)).map(Const::kind));
        let cases: Box<[Arc<str>]> = arms.iter().map(|(text, _)| Arc::from(*text)).collect();
        let values: Box<[u32]> = arms
            .into_iter()
            .map(|(_, value)| value)
            .chain(std::iter::once(fallback))
            .map(|value| self.const_id(value))
            .collect();
        let dst = self.alloc_kind(kind);
        let switch = |subject: Subject, rest: MaskId| {
            Op::Switch(Box::new(SwitchOp {
                dst,
                subject,
                cases: cases.clone(),
                values: values.clone(),
                rest,
            }))
        };
        match self.load_of(subject) {
            Some((_, key)) => {
                let site = self.site(key);
                let rest = self.top().mask();
                self.emit(switch(Subject::Site(site), rest));
                self.under(rest, |c| {
                    let a = c.node(subject)?;
                    c.release(a);
                    c.emit(switch(Subject::Reg(a), rest));
                    Ok(())
                })?;
            }
            None => {
                let a = self.node(subject)?;
                self.release(a);
                self.emit(switch(Subject::Reg(a), 0));
            }
        }
        Ok(dst)
    }

    fn string(&mut self, a: Reg) -> Reg {
        self.call(
            FunctionKind::Internal(InternalFunction::String),
            vec![Input::Reg(a)],
        )
    }

    fn branch(&mut self, cond: Reg, opcode: &'static str) -> (MaskId, MaskId) {
        let on_true = self.top().mask();
        let on_false = self.top().mask();
        self.emit(Op::Branch {
            cond,
            opcode,
            on_true,
            on_false,
        });
        (on_true, on_false)
    }

    fn merge(&mut self, mask: MaskId, a: Reg, b: Reg) -> Reg {
        self.release(a);
        self.release(b);
        let kinds = [a, b].map(|r| self.top().registers.value_kind(r));
        let dst = self.alloc_kind(Kind::shared(kinds.into_iter()));
        self.emit(Op::Merge { dst, mask, a, b });
        dst
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn node(&mut self, node: Id) -> Result<Reg> {
        if let Some(index) = self.tree.site(node) {
            self.emit(Op::FaultSite { index });
        }
        if self.shared.is_none() {
            return self.node_once(node);
        }
        let common = match &self.tree[node] {
            Expr::FunctionCall { .. } | Expr::MethodCall { .. }
                if self.stack.len() == 1 && self.shareable(node) =>
            {
                Some(Shared::Call(node))
            }
            _ => None,
        };
        if let Some(reg) = self.cached_load(&common) {
            return Ok(reg);
        }
        let out = self.node_once(node)?;
        self.remember_load(common, out);
        Ok(out)
    }

    fn node_once(&mut self, node: Id) -> Result<Reg> {
        if let Some(link) = self.linked(node) {
            return self.output_read(link);
        }
        if let Some(folded) = self.fold(node) {
            return Ok(folded);
        }
        if let Some((input, separator, index)) = self.tree.split_at(node) {
            let src = self.node(input)?;
            return Ok(self.unary(src, Kind::Str, |dst, src| Op::SplitAt {
                dst,
                src,
                separator,
                index,
            }));
        }
        Ok(match &self.tree[node] {
            Expr::Null => self.constant(Const::Null),
            Expr::Bool(v) => self.constant(Const::Bool(*v)),
            Expr::Number(v) => self.constant(Const::Number(*v)),
            Expr::String(v) => self.constant(Const::String(v.clone())),
            Expr::Pointer(depth) => self.pointer(*depth),
            Expr::Root => {
                let dst = self.alloc();
                self.emit(Op::RootEnv { dst });
                dst
            }
            Expr::Array(items) => {
                if !items.is_empty() {
                    if let Some(value) = self.tree.constant(node) {
                        let id = self.const_id(value);
                        let dst = self.alloc_kind(Kind::Dyn);
                        self.emit(Op::Const { dst, id });
                        return Ok(dst);
                    }
                }
                let regs = items
                    .iter()
                    .map(|n| self.node(*n))
                    .collect::<Result<Vec<_>>>()?;
                self.release_all(&regs);
                let dst = self.alloc();
                self.emit(Op::Array {
                    dst,
                    items: regs.into(),
                });
                dst
            }
            Expr::Object(pairs) => {
                let mut regs = Vec::with_capacity(pairs.len());
                for (key, value) in pairs.iter() {
                    let k = match &self.tree[*key] {
                        Expr::String(k) => ObjectKey::Static(k.clone()),
                        _ => {
                            let k = self.node(*key)?;
                            ObjectKey::Reg(self.string(k))
                        }
                    };
                    let v = self.node(*value)?;
                    regs.push((k, v));
                }
                regs.iter().for_each(|(k, v)| {
                    if let ObjectKey::Reg(k) = k {
                        self.release(*k);
                    }
                    self.release(*v);
                });
                let dst = self.alloc();
                self.emit(Op::Object {
                    dst,
                    pairs: regs.into(),
                });
                dst
            }
            Expr::Assignments { list, output } => {
                self.writes_env = true;
                let object = self.alloc();
                self.emit(Op::AssignBegin { dst: object });
                for (key, value) in list.iter() {
                    self.shared_writes |=
                        !matches!(&self.tree[*key], Expr::String(name) if !name.contains('.'));
                    let k = self.node(*key)?;
                    let v = self.node(*value)?;
                    self.emit(Op::AssignStep {
                        object,
                        key: k,
                        value: v,
                    });
                    self.release(k);
                    self.release(v);
                }
                match output {
                    Some(output) => {
                        let out = self.node(*output)?;
                        self.release(object);
                        out
                    }
                    None => object,
                }
            }
            Expr::Identifier(v) => {
                let share = Some(Shared::Env(v.as_ref()));
                if let Some(reg) = self.cached_load(&share) {
                    return Ok(reg);
                }
                let hinted = self.hint_key(v.to_string());
                let kind = node.kind.unwrap_or(hinted);
                let dst = self.alloc_kind(kind);
                let site = self.site(Some(v.to_string()));
                self.emit(Op::Env {
                    dst,
                    key: v.clone(),
                    site,
                });
                self.remember_load(share, dst);
                dst
            }
            Expr::Closure(body) => self.node(*body)?,
            Expr::Parenthesized(v) => self.node(*v)?,
            Expr::Member { node: n, property } => match self.member_fast(node) {
                Some(path) => self.loaded(path.into(), node.kind),
                None => match &self.tree[*property] {
                    Expr::String(key) => {
                        let hinted = match self.node_key(node) {
                            Some(k) => self.hint_key(k),
                            None => Kind::Dyn,
                        };
                        let kind = node.kind.unwrap_or(hinted);
                        let src = self.node(*n)?;
                        // A chained field may read a borrowed struct view. The VM
                        // retires the destination view before reading the source.
                        let dst = self.alloc_kind(kind);
                        self.release(src);
                        let site = self.site(None);
                        self.emit(Op::Field {
                            dst,
                            src,
                            key: key.clone(),
                            site,
                            nested: false,
                        });
                        dst
                    }
                    _ => {
                        // Keep this receiver private to its Fetch. A shared
                        // load may also have a consumer that needs the list.
                        let (a, source) =
                            match self.load_of(*n).filter(|_| self.tree.site(*n).is_none()) {
                                Some((load, Some(key))) => {
                                    let dst = self.alloc();
                                    let site = self.site(Some(key));
                                    self.emit(Op::IndexSource { dst, load, site });
                                    (dst, Some(site))
                                }
                                _ => (self.node(*n)?, None),
                            };
                        let b = self.node(*property)?;
                        self.release(a);
                        self.release(b);
                        let dst = self.alloc();
                        self.emit(Op::Fetch {
                            dst,
                            a,
                            b,
                            source,
                            projection: None,
                        });
                        dst
                    }
                },
            },
            Expr::TemplateString(parts) => {
                let mut regs = Vec::with_capacity(parts.len());
                for part in parts.iter() {
                    let arg = match &self.tree[*part] {
                        Expr::String(text) => {
                            Input::Const(self.const_id(Const::String(text.clone())))
                        }
                        _ => {
                            let r = self.node(*part)?;
                            Input::Reg(self.string(r))
                        }
                    };
                    regs.push(arg);
                }
                self.release_args(&regs);
                let dst = self.alloc_kind(Kind::Str);
                self.emit(Op::Join {
                    dst,
                    parts: regs.into(),
                });
                dst
            }
            Expr::Slice { node, to, from } => {
                let a = self.node(*node)?;
                let to = match to {
                    Some(t) => self.node(*t)?,
                    None => {
                        let len = self.alloc();
                        self.emit(Op::Len { dst: len, a });
                        let one = self.constant(Const::Number(Decimal::ONE));
                        self.binary(Binary::Subtract, len, one)
                    }
                };
                let from = match from {
                    Some(f) => self.node(*f)?,
                    None => self.constant(Const::Number(Decimal::ZERO)),
                };
                self.release_all(&[a, to, from]);
                let dst = self.alloc();
                self.emit(Op::Slice { dst, a, to, from });
                dst
            }
            Expr::Interval {
                left,
                right,
                left_bracket,
                right_bracket,
            } => {
                let a = self.node(*left)?;
                let b = self.node(*right)?;
                self.release_all(&[a, b]);
                let dst = self.alloc();
                self.emit(Op::Interval {
                    dst,
                    a,
                    b,
                    left: *left_bracket,
                    right: *right_bracket,
                });
                dst
            }
            Expr::Conditional {
                condition,
                on_true,
                on_false,
            } => {
                if let Some((a, b)) = self
                    .tree
                    .literal(*on_true)
                    .zip(self.tree.literal(*on_false))
                {
                    let cond = self.node(*condition)?;
                    let kind = Kind::shared([a.kind(), b.kind()].into_iter());
                    let (a, b) = (self.const_id(a), self.const_id(b));
                    self.release(cond);
                    let dst = self.alloc_kind(kind);
                    self.emit(Op::SelectConst { dst, cond, a, b });
                    return Ok(dst);
                }
                if let Some((subject, arms, fallback)) = self.switch_arms(node) {
                    return self.switch(subject, arms, fallback);
                }
                let cond = self.node(*condition)?;
                let (t, f) = self.branch(cond, "JumpIfFalse");
                self.release(cond);
                let a = self.under(t, |c| c.node(*on_true))?;
                let b = self.under(f, |c| c.node(*on_false))?;
                self.merge(t, a, b)
            }
            Expr::Unary {
                node: inner,
                operator,
            } => {
                if let Some(n) = self.tree.number(node) {
                    return Ok(self.constant(Const::Number(n)));
                }
                let a = self.node(*inner)?;
                match *operator {
                    Operator::Arithmetic(ArithmeticOperator::Add) => a,
                    Operator::Arithmetic(ArithmeticOperator::Subtract) => {
                        self.unary(a, Kind::Num, |dst, a| Op::Negate { dst, a })
                    }
                    Operator::Logical(LogicalOperator::Not) => {
                        self.unary(a, Kind::Bool, |dst, a| Op::Not { dst, a })
                    }
                    _ => {
                        return Err(CompilerError::UnknownUnaryOperator {
                            operator: operator.to_string(),
                        })
                    }
                }
            }
            Expr::Binary {
                left,
                right,
                operator,
            } => self.binary_node(*left, *operator, *right)?,
            Expr::FunctionCall {
                kind,
                arguments,
                draw,
            } => match kind {
                FunctionKind::Internal(_) | FunctionKind::Deprecated(_) => {
                    let function = FunctionRegistry::get_definition(kind).ok_or_else(|| {
                        CompilerError::UnknownFunction {
                            name: kind.to_string(),
                        }
                    })?;
                    let min = function.required_parameters();
                    let max = min + function.optional_parameters();
                    if arguments.len() < min || arguments.len() > max {
                        return Err(CompilerError::InvalidFunctionCall {
                            name: kind.to_string(),
                            message: "Invalid number of arguments".to_string(),
                        });
                    }
                    if let (
                        FunctionKind::Internal(f @ (InternalFunction::Max | InternalFunction::Min)),
                        [node],
                    ) = (kind, arguments.as_ref())
                    {
                        if let Expr::Array(items) = &self.tree[*node] {
                            if !items.is_empty() {
                                return self.extreme(kind, *f == InternalFunction::Max, items);
                            }
                        }
                    }
                    if Effect::function(kind) == Effect::Random {
                        let draw = Site::new(self.label, *draw);
                        let args = arguments
                            .iter()
                            .map(|a| self.arg(*a))
                            .collect::<Result<Vec<_>>>()?;
                        return Ok(self.drawn(kind.clone(), args, draw));
                    }
                    let query = match arguments.as_ref() {
                        [_] => RecordQuery::of(kind),
                        _ => None,
                    };
                    if let Some(dst) = self.load_call(kind, arguments, query) {
                        return Ok(dst);
                    }
                    if let Some(query) = query {
                        if let Some(dst) = self.guarded_record(kind, query, arguments[0])? {
                            return Ok(dst);
                        }
                    }
                    if let (
                        FunctionKind::Internal(
                            function @ (InternalFunction::Sum
                            | InternalFunction::Avg
                            | InternalFunction::Min
                            | InternalFunction::Max),
                        ),
                        [item],
                    ) = (kind, arguments.as_ref())
                    {
                        if matches!(
                            self.tree[*item],
                            Expr::FunctionCall {
                                kind: FunctionKind::Closure(ClosureFunction::Map),
                                ..
                            }
                        ) {
                            let (start, mask) = (self.top().program.steps.len(), self.top().mask);
                            let args = arguments
                                .iter()
                                .map(|a| self.arg(*a))
                                .collect::<Result<Vec<_>>>()?;
                            let dst = self.call(kind.clone(), args);
                            self.top().fold_region(start, mask, *function, dst);
                            return Ok(dst);
                        }
                    }
                    let args = arguments
                        .iter()
                        .map(|a| self.arg(*a))
                        .collect::<Result<Vec<_>>>()?;
                    let dst = self.call(kind.clone(), args);
                    self.top().quotient();
                    dst
                }
                FunctionKind::Closure(closure) => {
                    let argument = |index: usize| {
                        arguments.get(index).copied().ok_or_else(|| {
                            CompilerError::ArgumentNotFound {
                                index,
                                function: kind.to_string(),
                            }
                        })
                    };
                    let list_node = argument(0)?;
                    let (unguarded, coalesced) = self.tree.list_input(list_node);
                    let element_key = self.node_key(unguarded).map(|k| format!("{k}[]"));
                    let guarded = coalesced && self.load_of(unguarded).is_some();
                    let list_node = if guarded { unguarded } else { list_node };
                    let source = self.load_of(list_node).map(|(load, key)| {
                        let site = if load.from_root() {
                            self.site(key)
                        } else {
                            self.source_site(key)
                        };
                        (load, site)
                    });
                    let list = match source {
                        Some(_) => self.alloc(),
                        None => self.node(list_node)?,
                    };
                    let body = argument(1)?;
                    let body = match self.tree[body] {
                        Expr::Closure(inner) => inner,
                        _ => body,
                    };
                    let sequential = body.effects.assigns();
                    let hinted = match element_key.clone() {
                        Some(key) => self.hint_key(key),
                        None => Kind::Dyn,
                    };
                    let element_kind = list_node.element.unwrap_or(hinted);
                    let mut child = Builder::default();
                    child.program.element = Some(child.registers.pin(element_kind));
                    child.element_key = element_key;
                    self.stack.push(child);
                    let out = self.node(body);
                    let mut child = self.stack.pop().unwrap_or_default();
                    child.program.out = out?;
                    let imports: Box<[(Reg, Reg)]> = std::mem::take(&mut child.imports).into();
                    let body = child.seal();
                    self.release(list);
                    let dst = self.alloc_kind(match closure {
                        ClosureFunction::Count => Kind::Num,
                        ClosureFunction::One
                        | ClosureFunction::Some
                        | ClosureFunction::All
                        | ClosureFunction::None => Kind::Bool,
                        ClosureFunction::Map | ClosureFunction::Filter => Kind::List,
                        _ => Kind::Dyn,
                    });
                    self.emit(Op::Closure(Box::new(ClosureOp {
                        kind: *closure,
                        dst,
                        list,
                        source,
                        body,
                        imports,
                        sequential,
                        select: false,
                        guarded,
                        tally: None,
                    })));
                    dst
                }
            },
            Expr::MethodCall {
                kind,
                this,
                arguments,
            } => {
                let method = MethodRegistry::get_definition(kind).ok_or_else(|| {
                    CompilerError::UnknownFunction {
                        name: kind.to_string(),
                    }
                })?;
                let this = self.node(*this)?;
                let min = method.required_parameters() - 1;
                let max = min + method.optional_parameters();
                if arguments.len() < min || arguments.len() > max {
                    return Err(CompilerError::InvalidMethodCall {
                        name: kind.to_string(),
                        message: "Invalid number of arguments".to_string(),
                    });
                }
                let mut args = vec![Input::Reg(this)];
                for a in arguments.iter() {
                    args.push(self.arg(*a)?);
                }
                self.release_args(&args);
                let dst = self.alloc_kind(Self::returns(&method.return_type()));
                self.emit(Op::Method {
                    dst,
                    kind: kind.clone(),
                    args: args.into(),
                });
                dst
            }
            Expr::Error => return Err(CompilerError::UnexpectedErrorNode),
        })
    }

    fn equalities(&self, left: Id, right: Id) -> Option<(Id, Vec<Const>)> {
        let mut leaves = Vec::new();
        self.or_leaves(left, &mut leaves);
        self.or_leaves(right, &mut leaves);
        let mut subject: Option<(Id, String)> = None;
        let mut values = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            let Expr::Binary {
                left: l,
                operator: Operator::Comparison(ComparisonOperator::Equal),
                right: r,
            } = &self.tree[leaf]
            else {
                return None;
            };
            let key = self.node_key(*l)?;
            match &subject {
                // The same column spelling does not make a lexical read
                // equivalent to a root member on the row fallback.
                Some((prior, k))
                    if *k != key || prior.effects.reads_root() != l.effects.reads_root() =>
                {
                    return None
                }
                Some(_) => {}
                None => subject = Some((*l, key)),
            }
            values.push(self.tree.literal(*r)?);
        }
        subject.map(|(node, _)| (node, values))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn or_leaves(&self, node: Id, out: &mut Vec<Id>) {
        match &self.tree[node] {
            Expr::Binary {
                left,
                operator: Operator::Logical(LogicalOperator::Or),
                right,
            } => {
                self.or_leaves(*left, out);
                self.or_leaves(*right, out);
            }
            Expr::Parenthesized(inner) => self.or_leaves(*inner, out),
            _ => out.push(node),
        }
    }

    fn operand(&mut self, op: Binary, node: Id) -> Result<Reg> {
        match (op, &self.tree[node]) {
            (Binary::In, Expr::Array(_)) => match self.tree.constant(node) {
                Some(value) => Ok(self.constant(value)),
                None => self.node(node),
            },
            _ => self.node(node),
        }
    }

    fn binary_node(&mut self, left: Id, operator: Operator, right: Id) -> Result<Reg> {
        let simple = |op: Binary| Some(op);
        let op = match operator {
            Operator::Comparison(
                kind @ (ComparisonOperator::Equal | ComparisonOperator::NotEqual),
            ) => {
                let not = matches!(kind, ComparisonOperator::NotEqual);
                if let Some(value) = self.tree.literal(right) {
                    return self.compare_const(left, value, not);
                }
                // A null literal cannot fail or observe evaluation order.
                // Seal the same single-use test in either operand order.
                if matches!(self.tree[self.unwrap(right)], Expr::Null) {
                    return self.compare_const(left, Const::Null, not);
                }
                if matches!(self.tree[self.unwrap(left)], Expr::Null) {
                    return self.compare_const(right, Const::Null, not);
                }
                let eq = self.typed_binary(Binary::Equal, left, right)?;
                return Ok(if not {
                    self.unary(eq, Kind::Bool, |dst, a| Op::Not { dst, a })
                } else {
                    eq
                });
            }
            Operator::Comparison(ComparisonOperator::In) => simple(Binary::In),
            Operator::Comparison(ComparisonOperator::LessThan) => {
                simple(Binary::Compare(Compare::Less))
            }
            Operator::Comparison(ComparisonOperator::LessThanOrEqual) => {
                simple(Binary::Compare(Compare::LessOrEqual))
            }
            Operator::Comparison(ComparisonOperator::GreaterThan) => {
                simple(Binary::Compare(Compare::More))
            }
            Operator::Comparison(ComparisonOperator::GreaterThanOrEqual) => {
                simple(Binary::Compare(Compare::MoreOrEqual))
            }
            Operator::Arithmetic(ArithmeticOperator::Add) => simple(Binary::Add),
            Operator::Arithmetic(ArithmeticOperator::Subtract) => simple(Binary::Subtract),
            Operator::Arithmetic(ArithmeticOperator::Multiply) => simple(Binary::Multiply),
            Operator::Arithmetic(ArithmeticOperator::Divide) => simple(Binary::Divide),
            Operator::Arithmetic(ArithmeticOperator::Modulus) => simple(Binary::Modulo),
            Operator::Arithmetic(ArithmeticOperator::Power) => simple(Binary::Exponent),
            _ => None,
        };
        if let Operator::Logical(LogicalOperator::Or) = operator {
            if let Some((subject, values)) = self.equalities(left, right) {
                let a = self.node(subject)?;
                let id = self.const_id(Const::Array(values));
                self.release(a);
                let dst = self.alloc_kind(Kind::Bool);
                self.emit(Op::EqAny { dst, a, id });
                return Ok(dst);
            }
        }
        if let Some(op) = op {
            return self.typed_binary(op, left, right);
        }

        Ok(match operator {
            Operator::Comparison(ComparisonOperator::NotIn) => {
                let is_in = self.typed_binary(Binary::In, left, right)?;
                self.unary(is_in, Kind::Bool, |dst, a| Op::Not { dst, a })
            }
            Operator::Logical(LogicalOperator::Or) => {
                let a = self.node(left)?;
                let (t, f) = self.branch(a, "JumpIfTrue");
                let b = self.under(f, |c| c.node(right))?;
                self.merge(t, a, b)
            }
            Operator::Logical(LogicalOperator::And) => {
                let a = self.node(left)?;
                let (t, f) = self.branch(a, "JumpIfFalse");
                let b = self.under(t, |c| c.node(right))?;
                self.merge(f, a, b)
            }
            Operator::Logical(LogicalOperator::NullishCoalescing) => {
                let a = self.node(left)?;
                self.coalesced(a, right)?
            }
            _ => {
                return Err(CompilerError::UnknownBinaryOperator {
                    operator: operator.to_string(),
                })
            }
        })
    }

    fn coalesced(&mut self, a: Reg, right: Id) -> Result<Reg> {
        if let Some(value) = self.tree.constant(right) {
            let kind = match (&value, self.kind(a)) {
                (Const::Number(_), Kind::Num | Kind::Dyn) => Kind::Num,
                (Const::Bool(_), Kind::Bool | Kind::Dyn) => Kind::Bool,
                (Const::String(_), Kind::Str | Kind::Dyn) => Kind::Str,
                (Const::Array(items), Kind::List) if items.is_empty() => Kind::List,
                _ => Kind::Dyn,
            };
            let id = self.const_id(value);
            self.release(a);
            let dst = self.alloc_kind(kind);
            self.emit(Op::Coalesce { dst, a, id });
            return Ok(dst);
        }
        let null = self.top().mask();
        let other = self.top().mask();
        self.emit(Op::NullBranch { a, null, other });
        let b = self.under(null, |c| c.node(right))?;
        Ok(self.merge(other, a, b))
    }
}
