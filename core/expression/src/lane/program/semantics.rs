//! Instruction properties shared by the compiler, the executor and engine queries.
//! Derive them from the opcode so they cannot get stale after a rewrite.
use super::{
    Binding, ClosureOp, FetchFastTarget, Input, Kind, Load, ObjectKey, Op, Operand, Program, Reg,
    Subject,
};
use crate::lane::effect::Effect;
use std::sync::Arc;

// Borrow operands directly. In particular, a closure reads the parent side
// of its imports. Its child registers live in a different frame.
enum Inputs<'a> {
    Empty,
    One(Reg),
    Pair(Reg, Reg),
    Three(Reg, Reg, Reg),
    Registers(&'a [Reg]),
    Object(&'a [(ObjectKey, Reg)]),
    Arguments(&'a [Input]),
    Numeric(&'a Operand, &'a Operand),
    Operands(&'a [Operand]),
    Closure(&'a ClosureOp),
    // These instructions can pass an exceptional value through to a
    // register whose preferred storage kind is more specific.
    Forward(Reg),
    Merge(Reg, Reg),
}

impl Inputs<'_> {
    fn contains(&self, reg: Reg) -> bool {
        let operand = |o: &Operand| matches!(o, Operand::Reg(r) if *r == reg);
        match *self {
            Self::Empty => false,
            Self::One(a) | Self::Forward(a) => a == reg,
            Self::Pair(a, b) | Self::Merge(a, b) => a == reg || b == reg,
            Self::Three(a, b, c) => a == reg || b == reg || c == reg,
            Self::Registers(items) => items.contains(&reg),
            Self::Object(pairs) => pairs
                .iter()
                .any(|(k, v)| *v == reg || matches!(k, ObjectKey::Reg(r) if *r == reg)),
            Self::Arguments(args) => args.iter().any(|i| matches!(i, Input::Reg(r) if *r == reg)),
            Self::Numeric(a, b) => operand(a) || operand(b),
            Self::Operands(items) => items.iter().any(operand),
            // With a direct load, list is scratch space, not an input.
            Self::Closure(c) => {
                (c.source.is_none() && c.list == reg)
                    || c.imports.iter().any(|(from, _)| *from == reg)
            }
        }
    }
}

enum Access<'a> {
    Local,
    // These shortcuts leave unhandled lanes to masked fallback instructions.
    Column(u32),
    Scope,
    Read {
        site: u32,
        root: Option<&'a Arc<str>>,
    },
}

impl<'a> Access<'a> {
    fn path(site: u32, path: &'a [FetchFastTarget]) -> Self {
        let root = match path {
            [FetchFastTarget::Begin, FetchFastTarget::String(key), ..] => Some(key),
            _ => None,
        };
        Self::Read { site, root }
    }

    fn load(site: u32, load: &'a Load) -> Self {
        match load {
            Load::Env(key) => Self::Read {
                site,
                root: Some(key),
            },
            Load::Path(path) => Self::path(site, path),
        }
    }
}

enum Call<'a> {
    None,
    Builtin(Effect),
    Closure(&'a Program),
}

struct Semantics<'a> {
    dst: Option<Reg>,
    inputs: Inputs<'a>,
    access: Access<'a>,
    call: Call<'a>,
}

impl<'a> Semantics<'a> {
    fn control(inputs: Inputs<'a>) -> Self {
        Self {
            dst: None,
            inputs,
            access: Access::Local,
            call: Call::None,
        }
    }

    fn write(dst: Reg, inputs: Inputs<'a>) -> Self {
        Self {
            dst: Some(dst),
            ..Self::control(inputs)
        }
    }

    fn access(self, access: Access<'a>) -> Self {
        Self { access, ..self }
    }

    fn builtin(self, effect: Effect) -> Self {
        Self {
            call: Call::Builtin(effect),
            ..self
        }
    }
}

impl Op {
    // Inlining lets each query use only the fields it needs. Nothing is
    // allocated or added to the instruction stream.
    #[inline(always)]
    fn semantics(&self) -> Semantics<'_> {
        use Inputs::{Empty, One, Pair, Three};
        use Semantics as S;
        match self {
            Op::Const { dst, .. } => S::write(*dst, Empty),
            Op::Env { dst, key, site } => S::write(*dst, Empty).access(Access::Read {
                site: *site,
                root: Some(key),
            }),
            Op::Path { dst, path, site }
            | Op::Indexed {
                dst, path, site, ..
            } => S::write(*dst, Empty).access(Access::path(*site, path)),
            Op::RootEnv { dst } | Op::AssignBegin { dst } => {
                S::write(*dst, Empty).access(Access::Scope)
            }
            Op::LoadEq {
                dst, load, site, ..
            } => S::write(*dst, Empty).access(Access::load(*site, load)),
            Op::LoadIn { dst, a, load, site } => {
                S::write(*dst, One(*a)).access(Access::load(*site, load))
            }
            // The load and call share an internal scratch register. It is
            // produced inside the instruction, never an incoming operand.
            Op::LoadCall(c) => S::write(c.dst, Empty)
                .access(Access::load(c.site, &c.load))
                .builtin(Effect::function(&c.kind)),
            Op::Fetch { dst, a, b }
            | Op::Binary { dst, a, b, .. }
            | Op::Interval { dst, a, b, .. }
            | Op::Concat { dst, a, b } => S::write(*dst, Pair(*a, *b)),
            Op::Merge { dst, a, b, .. } => S::write(*dst, Inputs::Merge(*a, *b)),
            Op::Coalesce { dst, a, .. } | Op::Move { dst, src: a } => {
                S::write(*dst, Inputs::Forward(*a))
            }
            Op::Negate { dst, a }
            | Op::Not { dst, a }
            | Op::InRange { dst, a, .. }
            | Op::Len { dst, a }
            | Op::EqConst { dst, a, .. }
            | Op::EqAny { dst, a, .. }
            | Op::InConst { dst, a, .. }
            | Op::SelectConst { dst, cond: a, .. }
            | Op::Field { dst, src: a, .. } => S::write(*dst, One(*a)),
            Op::Slice { dst, a, to, from } => S::write(*dst, Three(*a, *to, *from)),
            Op::Array { dst, items } => S::write(*dst, Inputs::Registers(items)),
            Op::Object { dst, pairs } => S::write(*dst, Inputs::Object(pairs)),
            Op::Join { dst, parts } => S::write(*dst, Inputs::Arguments(parts)),
            Op::Extreme { dst, items, .. } => S::write(*dst, Inputs::Operands(items)),
            Op::Num { dst, a, b, .. }
            | Op::Cmp { dst, a, b, .. }
            | Op::Quotient { dst, a, b, .. } => S::write(*dst, Inputs::Numeric(a, b)),
            Op::Call {
                dst, kind, args, ..
            } => S::write(*dst, Inputs::Arguments(args)).builtin(Effect::function(kind)),
            Op::Method { dst, kind, args } => {
                S::write(*dst, Inputs::Arguments(args)).builtin(Effect::method(kind))
            }
            Op::SplitAt { dst, src, .. } => S::write(*dst, One(*src)).builtin(Effect::Pure),
            Op::Closure(c) => Semantics {
                dst: Some(c.dst),
                inputs: Inputs::Closure(c),
                access: match &c.source {
                    Some((load, site)) => Access::load(*site, load),
                    None => Access::Local,
                },
                call: Call::Closure(&c.body),
            },
            Op::Fold(fold) => S::write(fold.dst, Empty).access(Access::Column(fold.site)),
            Op::Switch(switch) => match switch.subject {
                Subject::Reg(r) => S::write(switch.dst, One(r)),
                Subject::Site(site) => S::write(switch.dst, Empty).access(Access::Column(site)),
            },
            Op::Branch { cond, .. } | Op::NullBranch { a: cond, .. } => S::control(One(*cond)),
            Op::AssignStep { object, key, value } => {
                S::control(Three(*object, *key, *value)).access(Access::Scope)
            }
            Op::DollarInsert { value, .. } => S::control(One(*value)).access(Access::Scope),
            Op::Rewind => S::control(Empty).access(Access::Scope),
            Op::Fail { .. } | Op::Stage { .. } => S::control(Empty),
        }
    }

    pub(super) fn site(&self) -> Option<u32> {
        match self.semantics().access {
            Access::Read { site, .. } | Access::Column(site) => Some(site),
            Access::Local | Access::Scope => None,
        }
    }

    pub(crate) fn dst(&self) -> Option<Reg> {
        self.semantics().dst
    }

    pub(crate) fn reads(&self, reg: Reg) -> bool {
        self.semantics().inputs.contains(reg)
    }
}

impl Program {
    /// Calls and closures can make evaluating unused table cells expensive.
    pub fn has_calls(&self) -> bool {
        self.steps
            .iter()
            .any(|step| !matches!(step.op.semantics().call, Call::None))
    }

    /// Whether a closure body can run without parent rows or random streams.
    pub fn pure(&self) -> bool {
        !self.draws
            && self.steps.iter().all(|step| {
                let op = step.op.semantics();
                matches!(op.access, Access::Local | Access::Column(_))
                    && !matches!(op.call, Call::Closure(_))
            })
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn calls_match(&self, accept: impl Fn(Effect) -> bool + Copy) -> bool {
        self.steps
            .iter()
            .all(|step| match step.op.semantics().call {
                Call::None => true,
                Call::Builtin(effect) => accept(effect),
                Call::Closure(body) => body.calls_match(accept),
            })
    }

    /// No random draws. Clock reads can still depend on the evaluation context.
    pub fn stable(&self) -> bool {
        self.calls_match(|effect| effect != Effect::Random)
    }

    /// No clock reads or random draws, including those inside closures.
    pub fn timeless(&self) -> bool {
        self.calls_match(|effect| effect == Effect::Pure)
    }

    // Closure bodies share the outer program's site indices. A scope
    // operation needs the full row regardless of the input bindings.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn can_bind(&self, accept: &mut impl FnMut(u32, Option<&Arc<str>>) -> bool) -> bool {
        self.steps.iter().all(|step| {
            let op = step.op.semantics();
            let bound = match op.access {
                Access::Local | Access::Column(_) => true,
                Access::Scope => false,
                Access::Read { site, root } => accept(site, root),
            };
            bound
                && match op.call {
                    Call::Closure(body) => body.can_bind(accept),
                    _ => true,
                }
        })
    }

    pub(super) fn opaque_with(&self, keys: &[Option<String>]) -> bool {
        !self.can_bind(&mut |site, _| keys.get(site as usize).is_some_and(Option::is_some))
    }

    pub fn needs_rows(&self, bound: &[Binding]) -> bool {
        !self.can_bind(&mut |site, _| Binding::resolved(bound, site))
    }

    pub fn row_roots(&self, bound: &[Binding]) -> Option<Vec<Arc<str>>> {
        let mut roots = Vec::new();
        self.can_bind(&mut |site, root| {
            if Binding::resolved(bound, site) {
                return true;
            }
            let Some(root) = root else { return false };
            if !roots.contains(root) {
                roots.push(root.clone());
            }
            true
        })
        .then_some(roots)
    }

    /// Mark typed registers that can also contain an untyped value. Registers
    /// are reused, so propagate conservatively until all copies agree.
    pub fn loose(&self) -> Vec<bool> {
        let mut loose = self.loose_registers();
        loose.resize(self.kinds.len(), false);
        loose
    }

    // Most programs have no exceptions. Keep output queries allocation-free
    // until the first typed register can receive an untyped value.
    pub(super) fn loose_registers(&self) -> Vec<bool> {
        let mut loose = Vec::new();
        let mut changed = true;
        while changed {
            changed = false;
            for step in &self.steps {
                let op = step.op.semantics();
                let Some(dst) = op.dst else { continue };
                let marked = |reg: Reg| loose.get(reg as usize) == Some(&true);
                let from = match op.inputs {
                    Inputs::Forward(a) => self.kinds[a as usize] == Kind::Dyn || marked(a),
                    // A typed merge can have a dynamic register for a null
                    // literal. Only propagate exceptions from typed arms.
                    Inputs::Merge(a, b) => marked(a) || marked(b),
                    _ => continue,
                };
                if from && self.kinds[dst as usize] != Kind::Dyn && !marked(dst) {
                    if loose.is_empty() {
                        loose.resize(self.kinds.len(), false);
                    }
                    loose[dst as usize] = true;
                    changed = true;
                }
            }
        }
        loose
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_reads_distinguish_registers_from_immediates_and_destinations() {
        let reads = |op: Op, dst, expected: &[Reg]| {
            assert_eq!(op.dst(), dst);
            let inputs: Vec<_> = (0..5).filter(|&reg| op.reads(reg)).collect();
            assert_eq!(inputs, expected);
        };
        reads(
            Op::Object {
                dst: 0,
                pairs: Box::new([(ObjectKey::Reg(1), 2), (ObjectKey::Static("k".into()), 3)]),
            },
            Some(0),
            &[1, 2, 3],
        );
        reads(
            Op::Join {
                dst: 2,
                parts: Box::new([Input::Const(1), Input::Reg(2)]),
            },
            Some(2),
            &[2],
        );
        reads(
            Op::Extreme {
                dst: 0,
                items: Box::new([Operand::Num(1.into()), Operand::Reg(4)]),
                largest: true,
            },
            Some(0),
            &[4],
        );
        reads(
            Op::AssignStep {
                object: 0,
                key: 1,
                value: 2,
            },
            None,
            &[0, 1, 2],
        );
    }

    #[test]
    fn only_register_backed_closures_read_the_list_operand() {
        for (source, reads_list) in [("map(items, # + 1)", false), ("map([a, b], # + 1)", true)] {
            let plan = crate::lane::LaneProgram::standard(source).unwrap();
            let op = &plan.program().steps.last().unwrap().op;
            let Op::Closure(c) = op else {
                panic!("expected a closure for {source}")
            };
            assert_eq!(c.source.is_none(), reads_list);
            assert_eq!(op.reads(c.list), reads_list);
        }
    }
}
