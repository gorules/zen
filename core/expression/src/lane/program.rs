use crate::compiler::{Compare, FetchFastTarget};
use crate::context::Site;
use crate::functions::{ClosureFunction, FunctionKind, MethodKind};
use crate::lane::effect::Effect;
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
    // The binding names only the list prefix. Never alias its column as
    // the result of the entire expression, even when this is the only op.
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
    Fetch {
        dst: Reg,
        a: Reg,
        b: Reg,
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
    Rewind,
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

#[derive(Debug, Clone, Default)]
pub struct Program {
    pub steps: Vec<Step>,
    pub regs: u32,
    pub masks: u32,
    pub out: Reg,
    pub element: Option<Reg>,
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
    pub rows: bool,
    pub consts: Vec<Const>,
    pub outputs: Vec<Reg>,
    pub memos: u32,
    pub layout: Option<Layout>,
    pub isolated: bool,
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

impl Op {
    pub(crate) fn dst(&self) -> Option<Reg> {
        match self {
            Op::Const { dst, .. }
            | Op::Env { dst, .. }
            | Op::RootEnv { dst }
            | Op::Path { dst, .. }
            | Op::Indexed { dst, .. }
            | Op::SplitAt { dst, .. }
            | Op::Fetch { dst, .. }
            | Op::Negate { dst, .. }
            | Op::Not { dst, .. }
            | Op::Binary { dst, .. }
            | Op::Interval { dst, .. }
            | Op::InRange { dst, .. }
            | Op::Slice { dst, .. }
            | Op::Len { dst, .. }
            | Op::Array { dst, .. }
            | Op::Object { dst, .. }
            | Op::Join { dst, .. }
            | Op::Concat { dst, .. }
            | Op::Extreme { dst, .. }
            | Op::Call { dst, .. }
            | Op::Method { dst, .. }
            | Op::Merge { dst, .. }
            | Op::Move { dst, .. }
            | Op::AssignBegin { dst }
            | Op::Num { dst, .. }
            | Op::Quotient { dst, .. }
            | Op::Cmp { dst, .. }
            | Op::EqConst { dst, .. }
            | Op::Field { dst, .. }
            | Op::LoadEq { dst, .. }
            | Op::LoadIn { dst, .. }
            | Op::EqAny { dst, .. }
            | Op::InConst { dst, .. }
            | Op::Coalesce { dst, .. }
            | Op::SelectConst { dst, .. } => Some(*dst),
            Op::Closure(c) => Some(c.dst),
            Op::Fold(fold) => Some(fold.dst),
            Op::Switch(switch) => Some(switch.dst),
            Op::LoadCall(call) => Some(call.dst),
            Op::Branch { .. }
            | Op::NullBranch { .. }
            | Op::AssignStep { .. }
            | Op::Fail { .. }
            | Op::Stage { .. }
            | Op::Rewind => None,
            Op::DollarInsert { object, .. } => *object,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(crate) fn reads(&self, reg: Reg) -> bool {
        let input = |i: &Input| matches!(i, Input::Reg(r) if *r == reg);
        let operand = |o: &Operand| matches!(o, Operand::Reg(r) if *r == reg);
        match self {
            Op::Const { .. }
            | Op::Env { .. }
            | Op::RootEnv { .. }
            | Op::Path { .. }
            | Op::Indexed { .. }
            | Op::LoadEq { .. }
            | Op::Fail { .. }
            | Op::Stage { .. }
            | Op::Rewind
            | Op::Fold(_)
            | Op::AssignBegin { .. } => false,
            Op::Fetch { a, b, .. }
            | Op::Binary { a, b, .. }
            | Op::Interval { a, b, .. }
            | Op::Concat { a, b, .. }
            | Op::Merge { a, b, .. } => *a == reg || *b == reg,
            Op::Negate { a, .. }
            | Op::Not { a, .. }
            | Op::InRange { a, .. }
            | Op::Len { a, .. }
            | Op::NullBranch { a, .. }
            | Op::EqConst { a, .. }
            | Op::LoadIn { a, .. }
            | Op::EqAny { a, .. }
            | Op::InConst { a, .. }
            | Op::Coalesce { a, .. } => *a == reg,
            Op::Slice { a, to, from, .. } => *a == reg || *to == reg || *from == reg,
            Op::Array { items, .. } => items.contains(&reg),
            Op::Object { pairs, .. } => pairs
                .iter()
                .any(|(k, v)| *v == reg || matches!(k, ObjectKey::Reg(r) if *r == reg)),
            Op::Join { parts, .. } => parts.iter().any(input),
            Op::Extreme { items, .. } => items.iter().any(operand),
            Op::Call { args, .. } | Op::Method { args, .. } => args.iter().any(input),
            Op::Branch { cond, .. } | Op::SelectConst { cond, .. } => *cond == reg,
            Op::Move { src, .. } | Op::Field { src, .. } | Op::SplitAt { src, .. } => *src == reg,
            Op::AssignStep { object, key, value } => *object == reg || *key == reg || *value == reg,
            Op::Closure(c) => c.list == reg || c.imports.iter().any(|(from, _)| *from == reg),
            Op::Switch(switch) => switch.subject == Subject::Reg(reg),
            Op::Num { a, b, .. } | Op::Cmp { a, b, .. } | Op::Quotient { a, b, .. } => {
                operand(a) || operand(b)
            }
            Op::LoadCall(_) => false,
            Op::DollarInsert { value, .. } => *value == reg,
        }
    }
}

impl Program {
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
        self.layout.is_none()
            && self.output_registers().iter().all(|&r| {
                matches!(
                    self.kinds.get(r as usize),
                    Some(Kind::Num | Kind::Bool | Kind::Str)
                )
            })
    }

    /// A coalesced or joined register can hold other values at runtime.
    /// Expose only kinds guaranteed for all input layouts.
    pub fn output_kinds(&self) -> impl Iterator<Item = Kind> + '_ {
        let loose = self.loose();
        self.output_registers().iter().map(move |&reg| {
            if self.layout.is_some() || loose[reg as usize] {
                Kind::Dyn
            } else {
                self.kinds[reg as usize]
            }
        })
    }

    pub fn loose(&self) -> Vec<bool> {
        let mut loose = vec![false; self.kinds.len()];
        let mut changed = true;
        while changed {
            changed = false;
            for step in &self.steps {
                let (dst, from) = match &step.op {
                    Op::Coalesce { dst, a, .. } => (
                        *dst,
                        self.kinds[*a as usize] == Kind::Dyn || loose[*a as usize],
                    ),
                    Op::Merge { dst, a, b, .. } => (*dst, loose[*a as usize] || loose[*b as usize]),
                    _ => continue,
                };
                if from && self.kinds[dst as usize] != Kind::Dyn && !loose[dst as usize] {
                    loose[dst as usize] = true;
                    changed = true;
                }
            }
        }
        loose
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
        self.id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Only closures and nested field reads need a look ahead. Their
        // decisions depend on later instructions, which are still untouched.
        for at in 0..self.steps.len() {
            let flag = match &self.steps[at].op {
                Op::Closure(c) => {
                    matches!(c.kind, ClosureFunction::Filter) && self.selects(at, c.dst)
                }
                Op::Field { dst, .. } => self.fields_only(at, *dst),
                _ => continue,
            };
            match &mut self.steps[at].op {
                Op::Closure(c) => {
                    c.select = flag;
                    c.body.finish(sites);
                }
                Op::Field { nested, .. } => *nested = flag,
                _ => unreachable!(),
            }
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

    fn selects(&self, at: usize, reg: Reg) -> bool {
        let mask = self.steps[at].mask;
        for step in &self.steps[at + 1..] {
            let allowed = match &step.op {
                Op::Closure(c) if c.list == reg => {
                    c.source.is_none() && !c.imports.iter().any(|(from, _)| *from == reg)
                }
                Op::Len { a, .. } if *a == reg => true,
                Op::Call {
                    kind: FunctionKind::Internal(crate::functions::InternalFunction::Len),
                    args,
                    ..
                } if matches!(args.as_ref(), [Input::Reg(r)] if *r == reg) => true,
                op => !op.reads(reg),
            };
            if !allowed {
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

    /// Calls and closures can make evaluating unused table cells expensive.
    pub fn has_calls(&self) -> bool {
        self.steps.iter().any(|step| {
            matches!(
                step.op,
                Op::Call { .. }
                    | Op::Method { .. }
                    | Op::Closure(_)
                    | Op::LoadCall(_)
                    | Op::SplitAt { .. }
            )
        })
    }

    pub fn pure(&self) -> bool {
        !self.draws
            && self.steps.iter().all(|step| {
                !matches!(
                    step.op,
                    Op::Env { .. }
                        | Op::Path { .. }
                        | Op::Indexed { .. }
                        | Op::RootEnv { .. }
                        | Op::LoadEq { .. }
                        | Op::LoadIn { .. }
                        | Op::LoadCall(_)
                        | Op::AssignBegin { .. }
                        | Op::AssignStep { .. }
                        | Op::Closure(_)
                        | Op::Rewind
                        | Op::DollarInsert { .. }
                )
            })
    }

    pub fn opaque(&self) -> bool {
        self.sealed
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn stable(&self) -> bool {
        self.steps.iter().all(|step| match &step.op {
            Op::Call { kind, .. } => Effect::function(kind) != Effect::Random,
            Op::LoadCall(call) => Effect::function(&call.kind) != Effect::Random,
            Op::Closure(closure) => closure.body.stable(),
            _ => true,
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn timeless(&self) -> bool {
        self.steps.iter().all(|step| match &step.op {
            Op::Call { kind, .. } => Effect::function(kind) == Effect::Pure,
            Op::LoadCall(call) => Effect::function(&call.kind) == Effect::Pure,
            Op::Method { kind, .. } => Effect::method(kind) == Effect::Pure,
            Op::Closure(closure) => closure.body.timeless(),
            _ => true,
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn opaque_with(&self, keys: &[Option<String>]) -> bool {
        let unkeyed = |site: u32| keys.get(site as usize).is_none_or(Option::is_none);
        self.steps.iter().any(|step| match &step.op {
            Op::Env { site, .. }
            | Op::Path { site, .. }
            | Op::Indexed { site, .. }
            | Op::LoadEq { site, .. }
            | Op::LoadIn { site, .. } => unkeyed(*site),
            Op::LoadCall(c) => unkeyed(c.site),
            Op::RootEnv { .. }
            | Op::AssignBegin { .. }
            | Op::AssignStep { .. }
            | Op::Rewind
            | Op::DollarInsert { .. } => true,
            Op::Closure(c) => {
                c.source.as_ref().is_some_and(|(_, site)| unkeyed(*site))
                    || c.body.opaque_with(keys)
            }
            _ => false,
        })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub fn needs_rows(&self, bound: &[Binding]) -> bool {
        self.steps
            .iter()
            .any(|step| Self::op_needs_rows(&step.op, bound))
    }

    fn op_needs_rows(op: &Op, bound: &[Binding]) -> bool {
        match op {
            Op::Env { site, .. }
            | Op::Path { site, .. }
            | Op::Indexed { site, .. }
            | Op::LoadEq { site, .. }
            | Op::LoadIn { site, .. } => {
                matches!(bound.get(*site as usize), None | Some(Binding::Row))
            }
            Op::RootEnv { .. }
            | Op::AssignBegin { .. }
            | Op::AssignStep { .. }
            | Op::Rewind
            | Op::DollarInsert { .. } => true,
            Op::Closure(c) => {
                c.source.as_ref().is_some_and(|(_, site)| {
                    matches!(bound.get(*site as usize), None | Some(Binding::Row))
                }) || c.body.needs_rows(bound)
            }
            Op::LoadCall(c) => matches!(bound.get(c.site as usize), None | Some(Binding::Row)),
            _ => false,
        }
    }

    pub fn row_roots(&self, bound: &[Binding]) -> Option<Vec<Arc<str>>> {
        let mut roots = Vec::new();
        self.collect_roots(bound, &mut roots).then_some(roots)
    }

    fn root_of(load: &Load) -> Option<Arc<str>> {
        match load {
            Load::Env(key) => Some(key.clone()),
            Load::Path(path) => match path.as_ref() {
                [FetchFastTarget::Begin, FetchFastTarget::String(key), ..] => Some(key.clone()),
                _ => None,
            },
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn collect_roots(&self, bound: &[Binding], roots: &mut Vec<Arc<str>>) -> bool {
        let rowed = |site: u32| matches!(bound.get(site as usize), None | Some(Binding::Row));
        let add = |load: Load, roots: &mut Vec<Arc<str>>| match Self::root_of(&load) {
            Some(root) => {
                if !roots.contains(&root) {
                    roots.push(root);
                }
                true
            }
            None => false,
        };
        for step in &self.steps {
            let ok = match &step.op {
                Op::Env { key, site, .. } if rowed(*site) => add(Load::Env(key.clone()), roots),
                Op::Path { path, site, .. } | Op::Indexed { path, site, .. } if rowed(*site) => {
                    add(Load::Path(path.clone()), roots)
                }
                Op::LoadEq { load, site, .. } | Op::LoadIn { load, site, .. } if rowed(*site) => {
                    add(load.clone(), roots)
                }
                Op::LoadCall(c) if rowed(c.site) => add(c.load.clone(), roots),
                Op::RootEnv { .. }
                | Op::AssignBegin { .. }
                | Op::AssignStep { .. }
                | Op::Rewind
                | Op::DollarInsert { .. } => false,
                Op::Closure(c) => {
                    let source = match &c.source {
                        Some((load, site)) if rowed(*site) => add(load.clone(), roots),
                        _ => true,
                    };
                    source && c.body.collect_roots(bound, roots)
                }
                _ => true,
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn site_of(op: &Op) -> Option<u32> {
        match op {
            Op::Env { site, .. }
            | Op::Path { site, .. }
            | Op::Indexed { site, .. }
            | Op::LoadEq { site, .. }
            | Op::LoadIn { site, .. } => Some(*site),
            Op::LoadCall(call) => Some(call.site),
            Op::Closure(c) => c.source.as_ref().map(|(_, site)| *site),
            Op::Fold(fold) => Some(fold.site),
            Op::Switch(switch) => match switch.subject {
                Subject::Site(site) => Some(site),
                Subject::Reg(_) => None,
            },
            _ => None,
        }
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
            let source = Self::site_of(&step.op)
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
                    && Self::site_of(&step.op)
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
            let source = Self::site_of(op).and_then(site_key);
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
            let own = Self::site_of(&step.op)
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
