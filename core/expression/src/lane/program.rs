mod packed;
mod semantics;
pub use packed::{PackedAccess, PackedPath, PackedRead};

use crate::compiler::{Compare, FetchFastTarget};
use crate::context::Site;
use crate::functions::{ClosureFunction, FunctionKind, MethodKind};
use crate::lexer::Bracket;
use crate::variable::Variable;
use crate::vm::VMError;
use rust_decimal::Decimal;
use std::sync::Arc;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

pub type Reg = u32;
pub type MaskId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Dyn,
    Num,
    Bool,
    Str,
    Date,
    List,
}

impl Kind {
    pub fn shared(kinds: impl Iterator<Item = Option<Kind>>) -> Kind {
        let mut kinds = kinds.flatten();
        match kinds.next() {
            Some(first) if kinds.all(|kind| kind == first) => first,
            _ => Kind::Dyn,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binding {
    Column(usize),
    Absent,
    Row,
}

impl Binding {
    fn resolved(bound: &[Self], site: u32) -> bool {
        matches!(
            bound.get(site as usize),
            Some(Self::Column(_) | Self::Absent)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Operand {
    Reg(Reg),
    Num(Decimal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumCmp {
    Order(Compare),
    Equal,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Const {
    Null,
    Bool(bool),
    Number(Decimal),
    String(Arc<str>),
    Array(Vec<Const>),
    Date(Option<chrono::DateTime<chrono_tz::Tz>>),
}

impl Drop for Const {
    fn drop(&mut self) {
        let Const::Array(items) = self else {
            return;
        };
        if !items.iter().any(|item| matches!(item, Const::Array(_))) {
            return;
        }
        let mut pending = std::mem::take(items);
        while let Some(mut item) = pending.pop() {
            if let Const::Array(inner) = &mut item {
                pending.append(inner);
            }
        }
    }
}

impl Const {
    pub fn kind(&self) -> Option<Kind> {
        match self {
            Const::Null => None,
            Const::Number(_) => Some(Kind::Num),
            Const::Bool(_) => Some(Kind::Bool),
            Const::String(_) => Some(Kind::Str),
            Const::Date(_) => Some(Kind::Date),
            Const::Array(_) => Some(Kind::Dyn),
        }
    }

    pub fn same(&self, other: &Const) -> bool {
        match (self, other) {
            (Const::Number(a), Const::Number(b)) => a.serialize() == b.serialize(),
            (Const::Date(a), Const::Date(b)) => {
                let key = |d: chrono::DateTime<chrono_tz::Tz>| {
                    (d.timestamp(), d.timestamp_subsec_nanos(), d.timezone())
                };
                a.map(key) == b.map(key)
            }
            (Const::Array(a), Const::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.same(y))
            }
            (a, b) => a == b,
        }
    }

    pub fn variable(&self) -> Variable {
        match self {
            Const::Null => Variable::Null,
            Const::Bool(b) => Variable::Bool(*b),
            Const::Number(n) => Variable::Number(*n),
            Const::String(s) => Variable::String(Symbol::from(s.as_ref())),
            Const::Array(items) => Variable::from_array(
                items
                    .iter()
                    .map(|item| match item {
                        Const::Array(_) => item.nested_variable(),
                        _ => item.variable(),
                    })
                    .collect(),
            ),
            Const::Date(d) => crate::lane::date::Date(*d).variable(),
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn nested_variable(&self) -> Variable {
        self.variable()
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn number(node: &crate::parser::Node) -> Option<Decimal> {
        use crate::lexer::{ArithmeticOperator, Operator};
        use crate::parser::Node;
        match node {
            Node::Number(n) => Some(*n),
            Node::Parenthesized(inner) => Const::number(inner),
            Node::Unary {
                node,
                operator: Operator::Arithmetic(ArithmeticOperator::Subtract),
            } => Const::number(node).map(|n| -n),
            Node::Unary {
                node,
                operator: Operator::Arithmetic(ArithmeticOperator::Add),
            } => Const::number(node),
            _ => None,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn of(node: &crate::parser::Node) -> Option<Const> {
        use crate::parser::Node;
        if let Some(n) = Const::number(node) {
            return Some(Const::Number(n));
        }
        match node {
            Node::Null => Some(Const::Null),
            Node::Bool(b) => Some(Const::Bool(*b)),
            Node::String(s) => Some(Const::String(Arc::from(*s))),
            Node::Array(items) => items
                .iter()
                .map(|n| Const::of(n))
                .collect::<Option<Vec<_>>>()
                .map(Const::Array),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Binary {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Exponent,
    Equal,
    In,
    Compare(Compare),
}

// The adjacent consumer can be folded into a record lookup. Other
// representations still execute the original pair of instructions.
#[derive(Debug, Clone)]
pub enum FetchProjection {
    Field(Arc<str>),
    NullTest,
}

/// A unary builtin that can observe a dense object through RecordView.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordQuery {
    Keys,
    Type,
}

impl RecordQuery {
    pub(super) fn of(kind: &FunctionKind) -> Option<Self> {
        use crate::functions::InternalFunction;
        match kind {
            FunctionKind::Internal(InternalFunction::Keys) => Some(Self::Keys),
            FunctionKind::Internal(InternalFunction::Type) => Some(Self::Type),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Op {
    Const {
        dst: Reg,
        id: u32,
    },
    Env {
        dst: Reg,
        key: Arc<str>,
        site: u32,
    },
    RootEnv {
        dst: Reg,
    },
    Path {
        dst: Reg,
        path: Box<[FetchFastTarget]>,
        site: u32,
    },
    Indexed {
        dst: Reg,
        site: u32,
        path: Box<[FetchFastTarget]>,
        at: usize,
    },
    SplitAt {
        dst: Reg,
        src: Reg,
        separator: Arc<str>,
        index: usize,
    },
    // A dynamic subscript evaluates its receiver before its key. A
    // bound list can stay in the column until Fetch resolves the index.
    IndexSource {
        dst: Reg,
        load: Load,
        site: u32,
    },
    Fetch {
        dst: Reg,
        a: Reg,
        b: Reg,
        source: Option<u32>,
        projection: Option<FetchProjection>,
    },
    Negate {
        dst: Reg,
        a: Reg,
    },
    Not {
        dst: Reg,
        a: Reg,
    },
    Binary {
        dst: Reg,
        op: Binary,
        a: Reg,
        b: Reg,
    },
    Interval {
        dst: Reg,
        a: Reg,
        b: Reg,
        left: Bracket,
        right: Bracket,
    },
    InRange {
        dst: Reg,
        a: Reg,
        lo: Decimal,
        hi: Decimal,
        left: Bracket,
        right: Bracket,
    },
    Slice {
        dst: Reg,
        a: Reg,
        to: Reg,
        from: Reg,
    },
    Len {
        dst: Reg,
        a: Reg,
    },
    Array {
        dst: Reg,
        items: Box<[Reg]>,
    },
    Object {
        dst: Reg,
        pairs: Box<[(ObjectKey, Reg)]>,
    },
    Join {
        dst: Reg,
        parts: Box<[Input]>,
    },
    Concat {
        dst: Reg,
        a: Reg,
        b: Reg,
    },
    Extreme {
        dst: Reg,
        items: Box<[Operand]>,
        largest: bool,
    },
    Call {
        dst: Reg,
        kind: FunctionKind,
        args: Box<[Input]>,
        draw: Site,
    },
    Method {
        dst: Reg,
        kind: MethodKind,
        args: Box<[Input]>,
    },
    Branch {
        cond: Reg,
        opcode: &'static str,
        on_true: MaskId,
        on_false: MaskId,
    },
    NullBranch {
        a: Reg,
        null: MaskId,
        other: MaskId,
    },
    Merge {
        dst: Reg,
        mask: MaskId,
        a: Reg,
        b: Reg,
    },
    Move {
        dst: Reg,
        src: Reg,
    },
    AssignBegin {
        dst: Reg,
    },
    AssignStep {
        object: Reg,
        key: Reg,
        value: Reg,
    },
    Closure(Box<ClosureOp>),
    Fail {
        error: VMError,
    },
    Num {
        dst: Reg,
        op: NumOp,
        a: Operand,
        b: Operand,
    },
    Cmp {
        dst: Reg,
        op: NumCmp,
        a: Operand,
        b: Operand,
    },
    EqConst {
        dst: Reg,
        a: Reg,
        value: Const,
        id: u32,
        not: bool,
    },
    Field {
        dst: Reg,
        src: Reg,
        key: Arc<str>,
        site: u32,
        nested: bool,
    },
    LoadEq {
        dst: Reg,
        load: Load,
        site: u32,
        id: u32,
        not: bool,
    },
    LoadIn {
        dst: Reg,
        a: Reg,
        load: Load,
        site: u32,
    },
    LoadCall(Box<LoadCall>),
    // A private source for a coalesced metadata call. A dense object
    // answers directly at 'out'. Otherwise load 'dst' and run the original
    // masked fallback and builtin, including all effects and fault sites.
    GuardedRecord {
        dst: Reg,
        load: Load,
        site: u32,
        query: RecordQuery,
        out: Reg,
        skip: usize,
    },
    EqAny {
        dst: Reg,
        a: Reg,
        id: u32,
    },
    InConst {
        dst: Reg,
        a: Reg,
        id: u32,
    },
    Coalesce {
        dst: Reg,
        a: Reg,
        id: u32,
    },
    SelectConst {
        dst: Reg,
        cond: Reg,
        a: u32,
        b: u32,
    },
    Stage {
        index: u32,
    },
    /// Change the diagnostic index without reviving a failed lane.
    FaultSite {
        index: u32,
    },
    Rewind,
    /// Detach a chained result without constructing an unobserved '$'.
    Snapshot {
        value: Reg,
    },
    DollarInsert {
        object: Option<Reg>,
        key: Arc<str>,
        value: Reg,
        copy: bool,
    },
    Fold(Box<FoldOp>),
    Quotient {
        dst: Reg,
        a: Operand,
        b: Operand,
        places: u8,
        rest: MaskId,
    },
    Switch(Box<SwitchOp>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    Reg(Reg),
    Site(u32),
}

#[derive(Debug, Clone)]
pub struct SwitchOp {
    pub dst: Reg,
    pub subject: Subject,
    pub cases: Box<[Arc<str>]>,
    pub values: Box<[u32]>,
    pub rest: MaskId,
}

#[derive(Debug, Clone)]
pub struct FoldOp {
    pub dst: Reg,
    pub function: crate::functions::InternalFunction,
    pub site: u32,
    pub filter: Option<Arc<str>>,
    pub field: Arc<str>,
    pub default: Option<(i64, u8)>,
    pub guarded: bool,
    pub rest: MaskId,
}

#[derive(Debug, Clone)]
pub struct LoadCall {
    pub dst: Reg,
    pub load: Load,
    pub site: u32,
    pub kind: FunctionKind,
    pub query: Option<RecordQuery>,
    pub args: Box<[u32]>,
    pub guarded: bool,
    pub memo: u32,
    pub scratch: Reg,
    pub call: Op,
}

#[derive(Debug, Clone, Copy)]
pub enum Input {
    Reg(Reg),
    Const(u32),
}

#[derive(Debug, Clone)]
pub enum ObjectKey {
    Static(Arc<str>),
    Reg(Reg),
}

#[derive(Debug, Clone)]
pub enum Load {
    Env(Arc<str>),
    Path(Box<[FetchFastTarget]>),
}

impl Load {
    pub(super) fn from_root(&self) -> bool {
        matches!(self, Self::Path(path) if matches!(path.first(), Some(FetchFastTarget::Root)))
    }
}

#[derive(Debug)]
pub struct ClosureOp {
    pub kind: ClosureFunction,
    pub dst: Reg,
    pub list: Reg,
    pub source: Option<(Load, u32)>,
    pub body: Program,
    pub imports: Box<[(Reg, Reg)]>,
    pub sequential: bool,
    pub select: bool,
    pub guarded: bool,
    pub tally: Option<Tally>,
}

#[derive(Debug, Clone)]
pub struct Tally {
    pub dst: Reg,
    pub function: crate::functions::InternalFunction,
    pub field: Arc<str>,
    pub default: Option<(i64, u8)>,
    pub rest: MaskId,
}

impl Clone for ClosureOp {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            dst: self.dst,
            list: self.list,
            source: self.source.clone(),
            body: self.body.clone(),
            imports: self.imports.clone(),
            sequential: self.sequential,
            select: self.select,
            guarded: self.guarded,
            tally: self.tally.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Step {
    pub mask: MaskId,
    pub op: Op,
}

impl Drop for Program {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        Self::detach(self, &mut pending);
        while let Some(mut body) = pending.pop() {
            Self::detach(&mut body, &mut pending);
        }
    }
}

impl Program {
    fn detach(program: &mut Program, pending: &mut Vec<Program>) {
        for step in &mut program.steps {
            if let Op::Closure(closure) = &mut step.op {
                if closure
                    .body
                    .steps
                    .iter()
                    .any(|s| matches!(s.op, Op::Closure(_)))
                {
                    pending.push(std::mem::take(&mut closure.body));
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum RootBinding {
    #[default]
    Scope,
    Record,
}

#[derive(Debug, Clone, Default)]
pub struct Program {
    pub steps: Vec<Step>,
    pub regs: u32,
    pub masks: u32,
    pub out: Reg,
    pub element: Option<Reg>,
    // The element is pinned for the body. Compute its non-field uses
    // once, including captures and structured outputs, before issuing it.
    pub(crate) whole_element: bool,
    pub writes_env: bool,
    /// A write through a local or an earlier output can reach another read.
    pub shared_writes: bool,
    pub chain: bool,
    pub(crate) assembled: bool,
    pub frames: usize,
    pub kinds: Vec<Kind>,
    pub sites: u32,
    pub id: u64,
    pub pinned: Vec<bool>,
    pub fixed: Vec<bool>,
    pub keys: Vec<String>,
    pub site_keys: Vec<Option<String>>,
    pub(super) roots: RootBinding,
    pub rows: bool,
    pub consts: Vec<Const>,
    pub outputs: Vec<Reg>,
    pub memos: u32,
    pub layout: Option<Layout>,
    pub isolated: bool,
    pub(super) observe_prefix: bool,
    pub draws: bool,
    pub sealed: bool,
    pub items: Memo<Arc<[Option<Arc<SourceItems>>]>>,
    pub dates: Memo<Arc<[bool]>>,
}

#[derive(Debug)]
pub struct SourceItems {
    pub fields: Vec<Arc<str>>,
    pub escapes: bool,
    pub loaded: bool,
}

#[derive(Debug, Default)]
pub struct Memo<T>(std::sync::OnceLock<T>);

impl<T> Clone for Memo<T> {
    fn clone(&self) -> Self {
        Self(std::sync::OnceLock::new())
    }
}

#[derive(Debug, Clone)]
pub enum Layout {
    Value(Reg),
    Struct(Box<[(Arc<str>, Layout)]>),
    List(Box<[Layout]>),
}

impl Layout {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn contains(&self, reg: Reg) -> bool {
        match self {
            Self::Value(value) => *value == reg,
            Self::List(items) => items.iter().any(|item| item.contains(reg)),
            Self::Struct(fields) => fields.iter().any(|(_, value)| value.contains(reg)),
        }
    }
}

impl Program {
    fn fetch_projection(&self, at: usize, reg: Reg) -> Option<FetchProjection> {
        let step = self.steps.get(at + 1)?;
        let projection = match &step.op {
            Op::Field { src, key, .. } if *src == reg => FetchProjection::Field(key.clone()),
            Op::EqConst {
                a,
                value: Const::Null,
                ..
            } if *a == reg => FetchProjection::NullTest,
            _ => return None,
        };
        if step.op.dst() == Some(reg) || step.mask != self.steps[at].mask {
            return None;
        }
        // A second use or a direct export (including a shaped output)
        // requires the actual value. Only a full overwrite retires it.
        for next in &self.steps[at + 2..] {
            if next.op.reads(reg) {
                return None;
            }
            if next.op.dst() == Some(reg) && next.mask == step.mask {
                return Some(projection);
            }
        }
        (!self.exported(reg)).then_some(projection)
    }

    /// This lowering requires the caller to guard record field bindings.
    /// Row execution still uses the original Root path, never an Env load.
    pub fn record_roots(&self) -> bool {
        self.roots == RootBinding::Record
    }

    /// Read sites in instruction order, including dynamic sites without a path.
    pub fn read_sites(&self) -> impl ExactSizeIterator<Item = Option<&str>> {
        self.site_keys.iter().map(|key| key.as_deref())
    }

    pub fn reads(&self) -> impl Iterator<Item = &str> {
        self.read_sites().flatten()
    }

    pub fn has_dynamic_scope(&self) -> bool {
        self.writes_env || self.chain || self.opaque()
    }

    fn output_registers(&self) -> &[Reg] {
        if self.outputs.is_empty() {
            std::slice::from_ref(&self.out)
        } else {
            &self.outputs
        }
    }

    // A shaped output is exported directly from the registers in its
    // layout. There is no final Array or Object instruction reading them.
    fn exported(&self, reg: Reg) -> bool {
        match &self.layout {
            Some(layout) => layout.contains(reg),
            None => self.output_registers().contains(&reg),
        }
    }

    pub fn output_count(&self) -> usize {
        self.output_registers().len()
    }

    pub fn scalar_outputs(&self) -> bool {
        if self
            .output_kinds()
            .all(|kind| matches!(kind, Kind::Num | Kind::Bool | Kind::Str))
        {
            return true;
        }
        // A numeric register recycled after coalescing a dynamic value
        // stays loose, and addition can also yield text. Neither binary
        // instruction can return a receiver. Follow only unconditional
        // copies of the final result, never a partial write or merge.
        let &[out] = self.output_registers() else {
            return false;
        };
        let mut result = match &self.layout {
            Some(Layout::Value(reg)) => *reg,
            Some(Layout::List(_) | Layout::Struct(_)) => return false,
            None => out,
        };
        for step in self.steps.iter().rev() {
            if step.mask != 0 {
                return false;
            }
            match step.op {
                Op::Snapshot { value } if value == result => {}
                Op::Move { dst, src } if dst == result => result = src,
                Op::Num { dst, .. } | Op::Binary { dst, .. } => return dst == result,
                _ => return false,
            }
        }
        false
    }

    /// Report the logical result, including values forwarded through typed
    /// registers. A structured result has no single register of its own.
    pub fn output_kinds(&self) -> impl Iterator<Item = Kind> + '_ {
        let loose = self.loose_registers();
        self.output_registers().iter().map(move |&out| {
            let reg = match &self.layout {
                Some(Layout::Struct(_)) => return Kind::Dyn,
                Some(Layout::List(_)) => return Kind::List,
                Some(Layout::Value(reg)) => *reg,
                None => out,
            } as usize;
            if loose.get(reg) == Some(&true) {
                Kind::Dyn
            } else {
                self.kinds.get(reg).copied().unwrap_or(Kind::Dyn)
            }
        })
    }

    pub(crate) fn whole(&self, reg: Reg) -> bool {
        self.exported(reg)
            || self.steps.iter().any(|step| {
                !matches!(&step.op, Op::Field { src, .. } if *src == reg) && step.op.reads(reg)
            })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn finish(&mut self, sites: u32) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.sites = sites;
        self.whole_element = self.element.is_some_and(|reg| self.whole(reg));
        self.id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut filters = false;
        for at in 0..self.steps.len() {
            if let Op::Closure(c) = &mut self.steps[at].op {
                filters |= c.kind == ClosureFunction::Filter;
                c.body.finish(sites);
                continue;
            }
            let flag = match &self.steps[at].op {
                Op::GuardedRecord {
                    out, skip, query, ..
                } => {
                    // A rewrite inside the fallback must keep the jump
                    // aligned with the same builtin and output register.
                    debug_assert!(matches!(
                        self.steps.get(at + *skip),
                        Some(Step { mask, op: Op::Call { dst, kind, .. } })
                            if *mask == self.steps[at].mask && dst == out
                                && RecordQuery::of(kind) == Some(*query)
                    ));
                    continue;
                }
                Op::Fetch {
                    source: Some(_),
                    dst,
                    ..
                } => {
                    let read = self.fetch_projection(at, *dst);
                    if let Op::Fetch { projection, .. } = &mut self.steps[at].op {
                        *projection = read;
                    }
                    continue;
                }
                Op::Field { dst, .. } => self.fields_only(at, *dst),
                _ => continue,
            };
            if let Op::Field { nested, .. } = &mut self.steps[at].op {
                *nested = flag;
            }
        }
        if filters {
            self.bind_selections();
        }
        self.frames = self.depth() + 1;
        self.draws = !self.stable();
        self.sealed = self.opaque_with(&self.site_keys);
    }

    fn fields_only(&self, at: usize, reg: Reg) -> bool {
        let mask = self.steps[at].mask;
        for step in &self.steps[at + 1..] {
            let read =
                !matches!(&step.op, Op::Field { src, .. } if *src == reg) && step.op.reads(reg);
            if read {
                return false;
            }
            if step.op.dst() == Some(reg) && step.mask == mask {
                return true;
            }
        }
        !self.exported(reg)
    }

    /// Whether execution depends on the row scope beyond bound column reads.
    pub fn needs_scope(&self) -> bool {
        self.has_dynamic_scope() || self.rows
    }

    pub fn opaque(&self) -> bool {
        self.sealed
    }

    pub fn dated(&self, key: &str) -> bool {
        let dates = self.dates.0.get_or_init(|| {
            self.site_keys
                .iter()
                .map(|site| {
                    site.as_deref()
                        .is_some_and(|site| self.dated_at(site, &self.site_keys))
                })
                .collect()
        });
        self.site_keys
            .iter()
            .zip(dates.iter())
            .any(|(site, dated)| *dated && site.as_deref() == Some(key))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn dated_at(&self, key: &str, keys: &[Option<String>]) -> bool {
        self.steps.iter().enumerate().all(|(at, step)| {
            let source = step
                .op
                .site()
                .and_then(|site| keys.get(site as usize)?.as_deref())
                .filter(|source| {
                    *source == key || DotPath::under(source, key) || DotPath::under(key, source)
                });
            let nested = match &step.op {
                Op::Closure(c) => c.body.dated_at(key, keys),
                _ => true,
            };
            nested
                && match (&step.op, source) {
                    (_, None) => true,
                    (Op::Env { dst, .. } | Op::Path { dst, .. }, Some(source)) => {
                        source == key && self.read_as_date(at, *dst)
                    }
                    _ => false,
                }
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn dated_field(&self, field: &str) -> bool {
        self.steps
            .iter()
            .enumerate()
            .all(|(at, step)| match &step.op {
                Op::Field { dst, key, .. } if key.as_ref() == field => self.read_as_date(at, *dst),
                Op::Closure(c) => c.body.dated_field(field),
                Op::Fold(fold) => {
                    fold.field.as_ref() != field && fold.filter.as_deref() != Some(field)
                }
                _ => true,
            })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn read_as_date(&self, at: usize, reg: Reg) -> bool {
        let rest = &self.steps[at + 1..];
        let until = rest.iter().position(|step| step.op.dst() == Some(reg));
        let rest = &rest[..until.map_or(rest.len(), |end| end + 1)];
        let returned = match self.outputs.is_empty() {
            true => self.out == reg || self.layout.is_some(),
            false => self.outputs.contains(&reg),
        };
        !returned
            && rest.iter().enumerate().all(|(after, step)| {
                !step.op.reads(reg)
                    || match &step.op {
                        Op::Method { .. } | Op::NullBranch { .. } => true,
                        Op::Binary { op, .. } => matches!(op, Binary::Compare(_)),
                        Op::Merge { dst, .. } => self.read_as_date(at + 1 + after, *dst),
                        Op::Call { kind, args, .. } => {
                            args.len() == 1
                                && matches!(
                                    kind,
                                    FunctionKind::Internal(
                                        crate::functions::InternalFunction::Date
                                    )
                                )
                        }
                        Op::EqConst { id, .. } => {
                            matches!(self.consts.get(*id as usize), Some(Const::Null))
                        }
                        _ => false,
                    }
            })
    }

    pub fn source_items(&self, key: &str) -> Option<Arc<SourceItems>> {
        let collect = |key: &str| {
            let mut fields = Vec::new();
            let escapes = self.collect_fields(key, &self.site_keys, &mut fields, false)?;
            let loaded = self.steps.iter().any(|step| {
                matches!(step.op, Op::Env { .. } | Op::Path { .. })
                    && step
                        .op
                        .site()
                        .and_then(|site| self.site_keys.get(site as usize)?.as_deref())
                        == Some(key)
            });
            Some(Arc::new(SourceItems {
                fields,
                escapes,
                loaded,
            }))
        };
        let sites = self.items.0.get_or_init(|| {
            let sites = self.site_keys.iter();
            sites.map(|site| collect(site.as_deref()?)).collect()
        });
        match self
            .site_keys
            .iter()
            .position(|s| s.as_deref() == Some(key))
        {
            Some(site) => sites[site].clone(),
            None => collect(key),
        }
    }

    pub fn itemized(&self, key: &str) -> bool {
        self.source_items(key)
            .is_some_and(|items| !items.escapes && !items.loaded && !items.fields.is_empty())
    }

    pub fn source_paths(&self, key: &str) -> Option<Vec<Arc<str>>> {
        let mut paths = Vec::new();
        self.collect_fields(key, &self.site_keys, &mut paths, true)?;
        Some(paths)
    }

    fn item_paths(body: &Program, element: Reg, deep: bool, paths: &mut Vec<Arc<str>>) -> bool {
        let mut chain: Vec<(Reg, Arc<str>)> = Vec::new();
        let mut add = |path: &Arc<str>| {
            if !paths.contains(path) {
                paths.push(path.clone());
            }
        };
        for inner in &body.steps {
            match &inner.op {
                Op::Field { src, key, dst, .. } if *src == element => {
                    chain.retain(|(reg, _)| reg != dst);
                    match deep {
                        true => chain.push((*dst, key.clone())),
                        false => add(key),
                    }
                }
                Op::Field { src, key, dst, .. } if chain.iter().any(|(reg, _)| reg == src) => {
                    let path = chain
                        .iter()
                        .find(|(reg, _)| reg == src)
                        .map(|(_, path)| Arc::from(format!("{path}.{key}")))
                        .unwrap_or_else(|| key.clone());
                    chain.retain(|(reg, _)| reg != dst);
                    chain.push((*dst, path));
                }
                op if op.reads(element) => return false,
                op => {
                    chain
                        .iter()
                        .filter(|(reg, _)| op.reads(*reg))
                        .for_each(|(_, path)| add(path));
                    if let Some(dst) = op.dst() {
                        chain.retain(|(reg, _)| *reg != dst);
                    }
                }
            }
        }
        chain
            .iter()
            .filter(|(reg, _)| *reg == body.out || body.outputs.contains(reg))
            .for_each(|(_, path)| add(path));
        true
    }

    fn collect_fields(
        &self,
        key: &str,
        keys: &[Option<String>],
        fields: &mut Vec<Arc<str>>,
        deep: bool,
    ) -> Option<bool> {
        let related = |other: &str| {
            other == key || DotPath::indexed(other, key) || DotPath::indexed(key, other)
        };
        let site_key = |site: u32| keys.get(site as usize).and_then(|k| k.as_deref());
        let mut lists: Vec<Reg> = Vec::new();
        let mut loaded: Vec<Reg> = Vec::new();
        for step in &self.steps {
            let op = &step.op;
            let source = op.site().and_then(site_key);
            let raw = match op {
                Op::Env { .. } | Op::Path { .. } => source == Some(key),
                Op::Coalesce { a, .. } => loaded.contains(a),
                _ => false,
            };
            let derived = match op {
                _ if raw => true,
                Op::Closure(c)
                    if source == Some(key) || (c.source.is_none() && lists.contains(&c.list)) =>
                {
                    let element = c.body.element;
                    let clean = c.imports.iter().all(|(from, _)| !lists.contains(from))
                        && element != Some(c.body.out)
                        && element.is_none_or(|el| Self::item_paths(&c.body, el, deep, fields));
                    if !clean {
                        return None;
                    }
                    matches!(c.kind, ClosureFunction::Filter)
                }
                Op::Fold(fold) if source == Some(key) => {
                    for field in std::iter::once(&fold.field).chain(fold.filter.iter()) {
                        if !fields.contains(field) {
                            fields.push(field.clone());
                        }
                    }
                    false
                }
                Op::LoadCall(call)
                    if source == Some(key)
                        && matches!(
                            call.kind,
                            FunctionKind::Internal(crate::functions::InternalFunction::Len)
                        ) =>
                {
                    false
                }
                Op::LoadEq { id, .. }
                    if source == Some(key)
                        && matches!(self.consts.get(*id as usize), Some(Const::Null)) =>
                {
                    false
                }
                _ if source.is_some_and(related) => return None,
                Op::Len { .. } => false,
                Op::Call {
                    kind: FunctionKind::Internal(crate::functions::InternalFunction::Len),
                    ..
                } => false,
                op if lists.iter().any(|r| op.reads(*r)) => return None,
                _ => false,
            };
            if let Op::Closure(c) = op {
                if !c.body.collect_nested(key, keys) {
                    return None;
                }
            }
            if let Some(dst) = op.dst() {
                lists.retain(|r| *r != dst);
                loaded.retain(|r| *r != dst);
                if derived {
                    lists.push(dst);
                }
                if raw {
                    loaded.push(dst);
                }
            }
        }
        if loaded.iter().any(|&reg| self.exported(reg)) {
            return None;
        }
        Some(lists.iter().any(|&reg| self.exported(reg)))
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn collect_nested(&self, key: &str, keys: &[Option<String>]) -> bool {
        let related = |other: &str| {
            other == key || DotPath::indexed(other, key) || DotPath::indexed(key, other)
        };
        self.steps.iter().all(|step| {
            let own = step
                .op
                .site()
                .and_then(|site| keys.get(site as usize).and_then(|k| k.as_deref()))
                .is_none_or(|k| !related(k));
            let nested = match &step.op {
                Op::Closure(c) => c.body.collect_nested(key, keys),
                _ => true,
            };
            own && nested
        })
    }

    pub fn depth(&self) -> usize {
        self.steps
            .iter()
            .filter_map(|s| match &s.op {
                Op::Closure(c) => Some(c.body.frames),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::LaneProgram;

    #[test]
    fn scalar_binary_results_keep_their_dynamic_kinds() {
        for source in [
            "x + y",
            "count(cart.items as p, p.n == null) + (item.n ?? 0)",
        ] {
            let mut code = LaneProgram::standard(source).unwrap().program().clone();
            assert_eq!(code.output_kinds().next(), Some(Kind::Dyn), "{source}");
            assert!(code.scalar_outputs(), "{source}");
            let src = code.out;
            code.out = code.regs;
            code.regs += 1;
            code.kinds.push(Kind::Dyn);
            code.steps.push(Step {
                mask: 0,
                op: Op::Move { dst: code.out, src },
            });
            assert!(code.scalar_outputs());
            code.steps.last_mut().unwrap().mask = 1;
            assert!(!code.scalar_outputs());
            code.steps.pop();
            code.out = src;
            code.steps.last_mut().unwrap().mask = 1;
            assert!(!code.scalar_outputs());
        }
    }

    #[test]
    fn scalar_members_do_not_prove_a_scalar_export() {
        for source in [
            "x ?? 0",
            "flag ? (x + y) : other",
            "{sum: x + y}",
            "[x + y]",
        ] {
            let plan = LaneProgram::standard(source).unwrap();
            assert!(!plan.program().scalar_outputs(), "{source}");
        }
        let mixed = LaneProgram::compile_many(&[("raw", "x"), ("sum", "x + y")], false).unwrap();
        assert!(!mixed.program().scalar_outputs());
    }
}
