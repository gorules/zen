//! Instruction properties shared by the compiler, the executor and engine queries.
//! Derive them from the opcode so they cannot get stale after a rewrite.
use super::{
    Binding, ClosureOp, FetchFastTarget, Input, Kind, Load, ObjectKey, Op, Operand, Program, Reg,
    Subject,
};
use crate::lane::effect::Effect;
use std::sync::Arc;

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
    Forward(Reg),
    Merge(Reg, Reg),
}

impl Inputs<'_> {
    fn contains(&self, reg: Reg) -> bool {
        self.any(|r| r == reg)
    }

    fn any(&self, mut visit: impl FnMut(Reg) -> bool) -> bool {
        match *self {
            Self::Empty => false,
            Self::One(a) | Self::Forward(a) => visit(a),
            Self::Pair(a, b) | Self::Merge(a, b) => visit(a) || visit(b),
            Self::Three(a, b, c) => visit(a) || visit(b) || visit(c),
            Self::Registers(items) => items.iter().copied().any(visit),
            Self::Object(pairs) => pairs
                .iter()
                .any(|(k, v)| visit(*v) || matches!(k, ObjectKey::Reg(r) if visit(*r))),
            Self::Arguments(args) => args.iter().any(|i| matches!(i, Input::Reg(r) if visit(*r))),
            Self::Numeric(a, b) => [a, b]
                .into_iter()
                .any(|o| matches!(o, Operand::Reg(r) if visit(*r))),
            Self::Operands(items) => items
                .iter()
                .any(|o| matches!(o, Operand::Reg(r) if visit(*r))),
            Self::Closure(c) => {
                (c.source.is_none() && visit(c.list))
                    || c.imports.iter().any(|(from, _)| visit(*from))
            }
        }
    }
}

enum Access<'a> {
    Local,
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
            Op::IndexSource { dst, load, site }
            | Op::GuardedRecord {
                dst, load, site, ..
            }
            | Op::LoadEq {
                dst, load, site, ..
            } => S::write(*dst, Empty).access(Access::load(*site, load)),
            Op::LoadIn { dst, a, load, site } => {
                S::write(*dst, One(*a)).access(Access::load(*site, load))
            }
            Op::LoadCall(c) => S::write(c.dst, Empty)
                .access(Access::load(c.site, &c.load))
                .builtin(Effect::function(&c.kind)),
            Op::Fetch { dst, a, b, .. }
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
            Op::DollarInsert { value, object, .. } => S {
                dst: *object,
                ..S::control(One(*value)).access(Access::Scope)
            },
            Op::Rewind => S::control(Empty).access(Access::Scope),
            Op::Snapshot { value } => S::control(One(*value)),
            Op::Fail { .. } | Op::Stage { .. } | Op::FaultSite { .. } => S::control(Empty),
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
    /// The binding owner can lend a record view only if every site for
    /// the same input is a view consumer. Constants belong to this body,
    /// including inside closures. Site numbers belong to the root program.
    #[doc(hidden)]
    pub fn record_site(&self, op: &Op) -> Option<u32> {
        match op {
            Op::IndexSource { site, .. } | Op::GuardedRecord { site, .. } => Some(*site),
            Op::LoadCall(c) if c.query.is_some() => Some(c.site),
            Op::LoadEq { site, id, .. }
                if matches!(self.consts.get(*id as usize), Some(super::Const::Null)) =>
            {
                Some(*site)
            }
            _ => None,
        }
    }

    // Filters can retain row indices while their consumers use only the
    // length or another closure. A view belongs to one list definition.
    // Follow future reads backwards so a masked reuse (e.g. the fallback
    // of a fold) does not extend the lifetime of a consumed filter.
    pub(super) fn bind_selections(&mut self) {
        use super::{ClosureFunction, FunctionKind, MaskId};
        use crate::functions::InternalFunction;

        struct Read {
            reg: Reg,
            mask: MaskId,
            projected: bool,
        }
        let mut live = smallvec::SmallVec::<[Read; 4]>::new();
        for (index, &kind) in self.kinds.iter().enumerate() {
            let reg = index as Reg;
            if kind == Kind::List && self.exported(reg) {
                live.push(Read {
                    reg,
                    mask: 0,
                    projected: false,
                });
            }
        }
        for step in self.steps.iter_mut().rev() {
            let op = step.op.semantics();
            let mut select = true;
            if let Some(dst) = op.dst.filter(|&r| self.kinds[r as usize] == Kind::List) {
                // A tally writes the numeric result on successful rows.
                // Only its residual rows receive the intermediate list.
                let mask = match &step.op {
                    Op::Closure(c) => c.tally.as_ref().map_or(step.mask, |t| t.rest),
                    _ => step.mask,
                };
                live.retain(|read| {
                    if read.reg != dst {
                        return true;
                    }
                    if mask == 0 || mask == read.mask {
                        select &= read.projected;
                        return false;
                    }
                    // A read outside the write mask can still see the
                    // older value. A single register view cannot serve
                    // both definitions, including a later merge or export.
                    select = false;
                    read.projected = false;
                    true
                });
            }
            // A consuming closure can reuse its list register as its
            // destination. Account for its inputs after retiring the write.
            op.inputs.any(|reg| {
                if self.kinds[reg as usize] != Kind::List {
                    return false;
                }
                let projected = match &step.op {
                    Op::Closure(c) => {
                        c.source.is_none()
                            && c.list == reg
                            && !c.imports.iter().any(|(from, _)| *from == reg)
                    }
                    Op::Len { .. } => true,
                    Op::Call {
                        kind: FunctionKind::Internal(InternalFunction::Len),
                        args,
                        ..
                    } => args.len() == 1,
                    _ => false,
                };
                if let Some(read) = live
                    .iter_mut()
                    .find(|r| r.reg == reg && r.mask == step.mask)
                {
                    read.projected &= projected;
                } else {
                    live.push(Read {
                        reg,
                        mask: step.mask,
                        projected,
                    });
                }
                false
            });
            if let Op::Closure(c) = &mut step.op {
                c.select = c.kind == ClosureFunction::Filter && select;
            }
        }
    }

    /// Only DollarInsert can write these locals. Every '$' read is
    /// dominated by an insertion and every other environment read has
    /// its own column. The caller still proves a regular record base
    /// with no pre-existing '$' local before lending blank scopes.
    #[doc(hidden)]
    pub fn column_chain(&self) -> bool {
        if !self.chain || self.shared_writes || self.isolated {
            return false;
        }
        let mut inserted = false;
        for step in &self.steps {
            if matches!(step.op, Op::Rewind) {
                // No other local stores are admitted. Restoring the
                // inserted dollar from the private root remains in Lane.
                continue;
            }
            if matches!(step.op, Op::DollarInsert { .. }) {
                inserted |= step.mask == 0;
                continue;
            }
            let semantics = step.op.semantics();
            if matches!(semantics.call, Call::Closure(_)) {
                return false;
            }
            match semantics.access {
                Access::Scope => return false,
                Access::Read { site, .. } | Access::Column(site) => {
                    let Some(Some(name)) = self.site_keys.get(site as usize) else {
                        return false;
                    };
                    if name.is_empty() || !inserted && (name == "$" || name.starts_with("$.")) {
                        return false;
                    }
                }
                Access::Local => {}
            }
        }
        inserted
    }

    /// Dedicated, unconditional result loads in the sealed program. One
    /// reverse walk excludes subsequent stores and consumers, including
    /// Snapshot, DollarInsert, closure imports and reads by other stages.
    /// Prefix and isolated exports have their own per-stage availability.
    #[doc(hidden)]
    pub fn borrowed_results(&self, mut accept: impl FnMut(u32, usize)) {
        if self.layout.is_some()
            || self.isolated
            || self.observe_prefix
            || self.shared_writes
            || self.has_dynamic_scope()
            || self.site_keys.is_empty()
        {
            return;
        }
        let mut outputs: smallvec::SmallVec<[Option<usize>; 16]> =
            smallvec::smallvec![None; self.regs as usize];
        for (slot, &reg) in self.output_registers().iter().enumerate() {
            let index = &mut outputs[reg as usize];
            *index = Some(if index.is_some() { usize::MAX } else { slot });
        }
        for step in self.steps.iter().rev() {
            let semantics = step.op.semantics();
            if let Some(dst) = semantics.dst {
                let output = outputs[dst as usize].take();
                if let Some(out) = output.filter(|&i| i != usize::MAX && step.mask == 0) {
                    match &step.op {
                        Op::Env { site, .. } | Op::Path { site, .. } => accept(*site, out),
                        // Entry compilation can export a load through a move.
                        // Only follow a unique, unconditional chain. A second
                        // consumer needs the actual register value in Lane.
                        Op::Move { src, .. } => {
                            let input = &mut outputs[*src as usize];
                            *input = Some(if input.is_none() { out } else { usize::MAX });
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            semantics.inputs.any(|reg| {
                outputs[reg as usize] = Some(usize::MAX);
                false
            });
        }
    }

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
    fn only_exclusive_unmasked_result_moves_can_borrow_the_source() {
        use super::super::Step;
        let mut code = Program::default();
        code.regs = 3;
        code.site_keys.push(Some("rec".into()));
        code.steps = vec![
            Step {
                mask: 0,
                op: Op::Env {
                    dst: 0,
                    key: "rec".into(),
                    site: 0,
                },
            },
            Step {
                mask: 0,
                op: Op::Move { dst: 1, src: 0 },
            },
            Step {
                mask: 0,
                op: Op::Move { dst: 2, src: 1 },
            },
        ];
        code.outputs = vec![2];
        let borrowed = |p: &Program| {
            let mut result = vec![];
            p.borrowed_results(|site, output| result.push((site, output)));
            result
        };
        assert_eq!(borrowed(&code), vec![(0, 0)]);
        code.steps[1].mask = 1;
        assert!(borrowed(&code).is_empty());
        code.steps[1].mask = 0;
        code.outputs.push(0);
        assert!(borrowed(&code).is_empty());
        code.outputs.pop();
        for at in [1, 3] {
            code.steps.insert(
                at,
                Step {
                    mask: 0,
                    op: Op::Snapshot { value: 0 },
                },
            );
            assert!(borrowed(&code).is_empty());
            code.steps.remove(at);
        }
    }

    #[test]
    fn fetched_null_tests_require_an_exclusive_same_mask_consumer() {
        use super::super::{FetchProjection, Layout, Step};
        let source = crate::lane::LaneProgram::standard("record[which] != null").unwrap();
        let mut code = source.program().clone();
        let (at, reg) = code
            .steps
            .iter()
            .enumerate()
            .find_map(|(at, step)| match &step.op {
                Op::Fetch {
                    dst,
                    projection: Some(FetchProjection::NullTest),
                    ..
                } => Some((at, *dst)),
                _ => None,
            })
            .expect("sealed null test");
        code.steps[at + 1].mask = 1;
        assert!(code.fetch_projection(at, reg).is_none());
        code.steps[at + 1].mask = 0;
        assert!(code.fetch_projection(at, reg).is_some());
        code.steps.push(Step {
            mask: 0,
            op: Op::Snapshot { value: reg },
        });
        assert!(code.fetch_projection(at, reg).is_none());
        code.steps.pop();
        code.layout = Some(Layout::List(Box::new([Layout::Value(reg)])));
        assert!(code.fetch_projection(at, reg).is_none());
    }

    #[test]
    fn list_reads_outside_a_guarded_overwrite_still_observe_the_filter() {
        use super::super::{Layout, Step};
        let source = crate::lane::LaneProgram::compile_writes(
            &[
                ("count", "len(filter(items, #.ok))"),
                ("total", "sum(map(items, #.v))"),
            ],
            &[],
        )
        .unwrap();
        let mut code = source.program().clone();
        let selected = |p: &Program| {
            p.steps
                .iter()
                .find_map(|s| match &s.op {
                    Op::Closure(c) => Some((c.dst, c.select)),
                    _ => None,
                })
                .unwrap()
        };
        let (reg, safe) = selected(&code);
        assert!(safe);
        let dst = code.outputs[0];
        let rest = code
            .steps
            .iter()
            .find_map(|step| match &step.op {
                Op::Closure(c) if c.kind == super::super::ClosureFunction::Map && c.dst == reg => {
                    Some(step.mask)
                }
                _ => None,
            })
            .expect("fold fallback recycles the list register");
        assert_ne!(rest, 0);
        code.masks += 1;
        for mask in [0, code.masks] {
            code.steps.push(Step {
                mask,
                op: Op::Len { dst, a: reg },
            });
            code.bind_selections();
            assert!(!selected(&code).1);
            code.steps.pop();
        }
        code.steps.push(Step {
            mask: 0,
            op: Op::Merge {
                dst: reg,
                mask: rest,
                a: reg,
                b: reg,
            },
        });
        code.bind_selections();
        assert!(!selected(&code).1);
        code.steps.pop();
        code.layout = Some(Layout::List(Box::new([Layout::Value(reg)])));
        code.bind_selections();
        assert!(!selected(&code).1);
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
