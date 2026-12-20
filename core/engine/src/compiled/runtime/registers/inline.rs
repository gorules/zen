//! Compose adjacent replacing calls in their caller's register file.
//! Coordinates point into the already linked functions. Neither a second
//! copy of Lane code nor a child Data object is needed for intermediate
//! versions. Observed calls keep the child's own probes and entry/exit
//! transitions, using the same issued instructions and column kernels.
use super::*;

pub(in crate::compiled::runtime) struct Inline {
    pub span: usize,
    pub inplace: bool,
    origins: Box<[Origin]>,
    // A single call already has exactly the right allocator and lifetimes.
    composed: Option<Box<Block>>,
    selector: Option<Box<SelectorBinding>>,
    wrapper: bool,
    demand: Option<bindings::Return>,
    // A named enhanced operand can keep additional output fields alive.
    // Only that variant needs a distinct publication.
    distinct_observed: bool,
}

// Resolve the argument names directly against the caller's original
// layout. No values or presence masks live in the plan. Reject an opaque
// selection before reading even one receiver.
struct SelectorBinding {
    path: Key,
    members: Option<bindings::Projection>,
    // A replacing child may consume only list lengths at its first
    // issue. Only these imports can cross a mixed selector as views.
    lengths: Box<[Key]>,
    fields: layout::Site<Option<SelectorSource>>,
}

enum SelectorSource {
    Fields(smallvec::SmallVec<[(usize, Key); 4]>),
    // The slot is known for this caller layout. The nested shape
    // and every mask must still come from the current input.
    Receiver { slot: usize, start: usize },
}

impl SelectorBinding {
    fn bind<'a>(
        &self,
        input: &Data<'a>,
        arguments: &bindings::Projection,
        selected: Option<&Rc<[usize]>>,
    ) -> Option<Data<'a>> {
        let fields = self.fields.bind(&input.fields, || {
            let slots = arguments.slots(input);
            layout::count("inline selector positions", slots.len());
            if slots.is_empty() {
                return None;
            }
            if let &[slot] = slots.as_slice() {
                let key = &input.fields[slot].0;
                if DotPath::within(&self.path, key) {
                    let start = key.len() + usize::from(key != &self.path);
                    return Some(SelectorSource::Receiver { slot, start });
                }
            }
            let slots = slots
                .iter()
                .map(|&slot| {
                    let key = &input.fields[slot].0;
                    Some((slot, Key::from(DotPath::tail(key, &self.path)?)))
                })
                .collect::<Option<_>>()?;
            Some(SelectorSource::Fields(slots))
        });
        let slots = match fields.as_ref()? {
            SelectorSource::Fields(slots) => slots,
            SelectorSource::Receiver { slot, start } => {
                let source = &input.fields[*slot].1;
                let path = &self.path[*start..];
                let direct = Data::native_argument(source, path, self.members.as_ref()?, selected);
                if direct.is_some() || self.lengths.is_empty() || source.has_dating() {
                    return direct;
                }
                let picked = selected.map(|at| source.borrow_rows(at));
                let parent = Data::bind_member(
                    picked.as_ref().unwrap_or(source),
                    path,
                    data::MemberUse::Length,
                );
                // A scalar or array can change a join or fault on the
                // child read. Preserve both joins in the general caller.
                let rows = parent.len();
                if (0..rows).any(|row| parent.read().shape(row).irregular()) {
                    return None;
                }
                let fields = self
                    .lengths
                    .iter()
                    .map(|key| {
                        let leaf = Data::bind_member(&parent, key, data::MemberUse::Length);
                        (key.clone(), leaf)
                    })
                    .collect();
                return Some(Data::from_fields(rows, fields));
            }
        };
        // Ranks belong to the live argument, never to a layout. Preserve
        // them through the ordinary projection when they are present.
        let mut argument = if input.order.is_some() {
            let mut data = arguments.bind(input, selected);
            for ((name, _), (_, tail)) in data.fields.iter_mut().zip(slots) {
                *name = tail.clone();
            }
            if let Some(order) = &mut data.order {
                for (key, _) in order {
                    *key = Key::from(DotPath::tail(key, &self.path)?);
                }
            }
            data
        } else {
            let fields = slots
                .iter()
                .map(|(slot, key)| {
                    let field = &input.fields[*slot].1;
                    (
                        key.clone(),
                        selected.map_or_else(|| field.clone(), |at| field.borrow_rows(at)),
                    )
                })
                .collect();
            Data::from_fields(selected.map_or(input.rows, |at| at.len()), fields)
        };
        // Even on the same layout an absent projected record can change
        // what the graph entry and its first single-edge join observe.
        argument.mark_absent_record();
        argument.nulls.is_none().then_some(argument)
    }
}

#[derive(Clone, Copy)]
enum Origin {
    Local(usize),
    Child {
        stage: proof::CallStage,
        caller: usize,
        delete_nulls: bool,
    },
}

#[derive(Clone, Copy)]
pub(in crate::compiled::runtime) struct Code<'p> {
    outer: &'p [Instruction],
    linked: Option<(&'p [Function], &'p [Origin])>,
    normalized: bool,
}

impl<'p> Code<'p> {
    pub(super) fn local(outer: &'p [Instruction]) -> Self {
        Self {
            outer,
            linked: None,
            normalized: false,
        }
    }

    pub fn op(self, i: usize) -> &'p Instruction {
        let Some((functions, origins)) = self.linked else {
            return &self.outer[i];
        };
        match origins[i] {
            Origin::Local(pc) => &self.outer[pc],
            Origin::Child { stage, .. } => stage.instruction(functions),
        }
    }

    pub fn outer(self) -> &'p [Instruction] {
        self.outer
    }

    pub fn iter(self) -> impl Iterator<Item = &'p Instruction> {
        let len = self
            .linked
            .map_or(self.outer.len(), |(_, origins)| origins.len());
        (0..len).map(move |i| self.op(i))
    }

    pub fn normalized(self) -> bool {
        self.normalized
    }

    pub fn replacing(self) -> bool {
        self.linked.is_some()
    }

    pub fn child(self, i: usize) -> Option<(proof::CallStage, &'p LinkedStep)> {
        let (_, origins) = self.linked?;
        match origins[i] {
            Origin::Child { stage, caller, .. } => Some((stage, &self.outer[caller].step)),
            Origin::Local(_) => None,
        }
    }

    // These inputs belong exclusively to this issue. Every compute in
    // the interval replaces the entire scope. The allocator never reuses
    // an import from a superseded scope, even under the same name.
    pub(super) fn enter(
        self,
        i: usize,
        args: &Arguments,
        file: &mut File<'_>,
        rows: usize,
    ) -> bool {
        let Some((_, origins)) = self.linked else {
            return false;
        };
        let Origin::Child {
            caller,
            stage,
            delete_nulls,
        } = origins[i]
        else {
            return false;
        };
        if stage.first {
            let call = &self.outer[caller].step;
            file.enter(
                args,
                &self.op(i).step,
                call.dates.bind(self.normalized),
                rows,
                "inline child",
            );
        }
        // A composed allocator has already encoded the live ending
        // stores. Only a borrowed single-child block needs this flag.
        delete_nulls && self.outer.len() == 1
    }
}

impl Inline {
    pub fn prepare(functions: &mut [Function]) {
        for id in 0..functions.len() {
            let f = &functions[id];
            if !proof::Embedded::caller(f) {
                continue;
            }
            for pc in 0..functions[id].code.len() {
                if let Some(body) = proof::Embedded::selected(&functions[id].code[pc].step) {
                    let mut dates = std::mem::take(&mut functions[id].code[pc].step.dates);
                    let first = &functions[body.target.0].code[body.range.start()];
                    dates.registers(&first.step);
                    let width = first.block.as_ref().expect("register child").registers;
                    let fun = &mut functions[id];
                    fun.code[pc].step.dates = dates;
                    fun.scratch.registers = fun.scratch.registers.max(width);
                    let bindings::Binding::Call(call) = &mut fun.code[pc].step.binding else {
                        unreachable!("embedded call")
                    };
                    call.selected = Some(body);
                    if let Some(body) = proof::Embedded::derive(&fun.code[pc].step) {
                        let inner =
                            &functions[body.target.0].code[body.range.start()..body.range.end()];
                        let masked = inner.iter().all(|op| op.schedule.masked());
                        functions[id].code[pc].schedule = proof::Schedule::Embedded { masked };
                    }
                }
            }
        }
    }

    pub fn link(functions: &mut [Function]) {
        for id in 0..functions.len() {
            let mut pc = 0;
            while pc < functions[id].code.len() {
                let outer = &functions[id].code[pc..];
                if let Some(plan) = Self::build(functions, outer) {
                    let width = plan.block(functions).registers;
                    let fun = &mut functions[id];
                    let bindings::Binding::Call(call) = &mut fun.code[pc].step.binding else {
                        unreachable!("inline entry")
                    };
                    fun.scratch.registers = fun.scratch.registers.max(width);
                    pc += plan.span;
                    call.inline = Some(Box::new(plan));
                } else {
                    pc += 1;
                }
            }
        }
    }

    fn build(functions: &[Function], outer: &[Instruction]) -> Option<Self> {
        let mut origins = Vec::new();
        let mut span = 0;
        for (pc, op) in outer.iter().enumerate() {
            let s = &op.step;
            if pc != 0 {
                let dst = outer[pc - 1].step.action.dst;
                if s.action.src.direct() != Some(dst)
                    || !op.release.contains(&dst)
                    || op.branch.is_some()
                {
                    break;
                }
            }
            if s.fork.is_some()
                || s.plan.publication != plan::Publication::Replace
                || !s.expose.is_empty()
            {
                break;
            }
            // Never reinterpret a prefixed object as a flat input. An
            // adjacent selector of precisely that wrapper cancels it for
            // the registers alone. Both wrappers remain in the trace.
            let selector = match &s.action.select {
                Some(Selector::Path(program)) => {
                    let Some(path) = program.path() else { break };
                    (!path.is_empty()).then_some(path)
                }
                None => None,
                _ => break,
            };
            if pc != 0
                && selector
                    != outer[pc - 1]
                        .step
                        .action
                        .publish
                        .path
                        .as_deref()
                        .filter(|p| !p.is_empty())
            {
                break;
            }
            match &s.action.op {
                Op::Call(_) => {
                    let Some(body) = proof::Embedded::straight(s) else {
                        break;
                    };
                    let range = body.range;
                    if !matches!(
                        s.plan.input,
                        plan::Input::Slot(..) | plan::Input::Join(..) | plan::Input::Arm(..)
                    ) {
                        break;
                    }
                    for inner in range.start()..range.end() {
                        let stage = body.stage(functions, inner);
                        origins.push(Origin::Child {
                            stage,
                            caller: pc,
                            delete_nulls: stage.ending,
                        });
                    }
                }
                Op::Compute(_) if pc != 0 && op.schedule.linear() => {
                    origins.push(Origin::Local(pc));
                }
                _ => break,
            }
            span += 1;
        }
        if span == 0 {
            return None;
        }
        let last = &outer[span - 1].step;
        let selector = match &outer[0].step.action.select {
            Some(Selector::Path(program)) => program.path().filter(|p| !p.is_empty()).map(|path| {
                let bindings::Binding::Call(call) = &outer[0].step.binding else {
                    unreachable!("inline call")
                };
                let Origin::Child { stage, .. } = origins[0] else {
                    unreachable!("inline entry")
                };
                let lengths = match &stage.instruction(functions).step.action.op {
                    Op::Compute(c) if c.program.independent_lengths() && !c.program.root() => {
                        c.program.reads().map(Key::from).collect()
                    }
                    _ => Box::default(),
                };
                Box::new(SelectorBinding {
                    path: Key::from(path),
                    lengths,
                    members: call
                        .arguments
                        .as_ref()
                        .and_then(|args| args.relative(Some(path))),
                    fields: Default::default(),
                })
            }),
            _ => None,
        };
        let wrapper = last
            .action
            .publish
            .path
            .as_deref()
            .is_some_and(|p| !p.is_empty());
        // Two successive sole endings are idempotent. The parent's sink
        // already removes those nulls. The observer applies the logical
        // ending to its own view before the caller's output transition.
        if let [output, sink] = &outer[span..] {
            if !wrapper
                && output.step.action.terminal
                && output.step.plan.publication == plan::Publication::Pass
                && sink.step.plan.publication == plan::Publication::Pass
                && matches!(output.step.plan.input, plan::Input::Join(id, plan::Ownership::Take) if id == last.action.dst)
                && matches!(sink.step.plan.input, plan::Input::Sink(id, plan::Ownership::Take) if id == output.step.action.dst)
            {
                if let Some(Origin::Child { delete_nulls, .. }) = origins.last_mut() {
                    *delete_nulls = false;
                }
            }
        }
        let inplace = outer[0].step.action.src.direct() == Some(last.action.dst);
        let mut plan = Self {
            span,
            inplace,
            origins: origins.into(),
            composed: None,
            selector,
            wrapper,
            demand: None,
            distinct_observed: false,
        };
        let code = plan.code(functions, outer, false);
        if span > 1 {
            let mut alloc = Allocator::default();
            for op in code.iter() {
                if !alloc.push(op) {
                    return None;
                }
            }
            let mut composed = alloc.finish(code);
            // A replacing lexical consumer reads values only. Missing and
            // explicit null supply the same Lane operand, and no incoming
            // field escapes that issue. The observer applies the ending to
            // its own view. Keep masks for projections and root reads.
            for (i, origin) in plan.origins.iter().enumerate() {
                if !matches!(
                    origin,
                    Origin::Child {
                        delete_nulls: true,
                        ..
                    }
                ) {
                    continue;
                }
                if i + 1 < plan.origins.len() {
                    let next = &code.op(i + 1).step;
                    if matches!(&next.action.op, Op::Compute(c)
                        if !c.program.root() && c.program.reads().all(DotPath::plain))
                    {
                        continue;
                    }
                }
                let Op::Compute(c) = &code.op(i).step.action.op else {
                    unreachable!()
                };
                let issue = &mut composed.issues[i];
                for (store, key) in issue.outputs.iter_mut().zip(&c.outputs) {
                    if !key.contains('.')
                        && issue
                            .retire
                            .binary_search_by_key(&store.reg.0, |r| r.0)
                            .is_err()
                    {
                        store.mode = StoreMode::Merge(None);
                    }
                }
            }
            plan.composed = Some(Box::new(composed));
        }
        if let bindings::Binding::Call(call) = &last.binding {
            plan.distinct_observed = !std::ptr::eq(call.as_ref(), call.binding(true, true));
            let fields = if wrapper {
                // The linked return has already translated the wrapper
                // back into child names. A whole wrapper has no demand.
                call.demand.first().map(|demand| demand.fields.clone())
            } else {
                call.visible.as_ref().map(|fields| Arc::new(fields.clone()))
            };
            if let Some(fields) = fields {
                let code = plan.code(functions, outer, false);
                let exports = plan.block(functions).stores(code)?.selected(&fields);
                plan.demand = Some(bindings::Return {
                    fields,
                    exports: Some(exports),
                    ending: None,
                    relay: None,
                });
            }
        }
        Some(plan)
    }

    fn code<'p>(
        &'p self,
        functions: &'p [Function],
        outer: &'p [Instruction],
        normalized: bool,
    ) -> Code<'p> {
        Code {
            outer: &outer[..self.span],
            linked: Some((functions, &self.origins)),
            normalized,
        }
    }

    pub fn block<'p>(&'p self, functions: &'p [Function]) -> &'p Block {
        self.composed.as_deref().unwrap_or_else(|| {
            let Origin::Child { stage, .. } = self.origins[0] else {
                unreachable!()
            };
            stage
                .instruction(functions)
                .block
                .as_deref()
                .expect("register child")
        })
    }

    pub fn exports(&self, enhanced: bool) -> Option<&bindings::Return> {
        // Enhanced reads may add an escaping field downstream. Keep the
        // final versions until publication in the observer's binding.
        if enhanced && self.distinct_observed {
            None
        } else {
            self.demand.as_ref()
        }
    }

    pub fn publish<'a>(&self, last: &LinkedStep, mut output: Data<'a>, enhanced: bool) -> Data<'a> {
        if !self.wrapper && !(enhanced && self.distinct_observed) {
            return output;
        }
        let bindings::Binding::Call(call) = &last.binding else {
            unreachable!()
        };
        let call = call.binding(enhanced, enhanced);
        if self.wrapper {
            let path = last.action.publish.path.as_deref().expect("wrapped return");
            if self.exports(enhanced).is_some() && !output.fields.is_empty() {
                Census::domain("projected prefix fields", output.fields.len(), 0);
                return output.prefix_fields(path, Some(call));
            }
            output = output.into_prefix(path, Some(call));
        }
        if let Some(fields) = &call.visible {
            output.retain_fields(fields);
        }
        output
    }

    pub fn bind<'p, 'a, 's>(
        &'p self,
        functions: &'p [Function],
        outer: &'p [Instruction],
        input: &mut Data<'a>,
        selected: Option<&Rc<[usize]>>,
        ownership: plan::Ownership,
        normalized: bool,
    ) -> Option<BoundBlock<'p, 'a, 's>> {
        // A projected opaque root can change the receiver at either
        // join. Keep the graph call's two joins for precisely that case.
        if input.root().is_some() || input.nulls.is_some() || input.tracking.is_some() {
            Census::domain("inline receiver rejected", 1, 0);
            return None;
        }
        let block = self.block(functions);
        let code = self.code(functions, outer, normalized);
        if self.selector.is_some() || selected.is_some() || !ownership.transfers() {
            let bindings::Binding::Call(call) = &outer[0].step.binding else {
                unreachable!()
            };
            // Narrow a shared input before gathering. Its complete logical
            // version belongs to the caller's frozen view. Opaque selectors
            // can change the receiver checks and need the ordinary guard.
            if !input.fields.record_layout() {
                Census::domain("inline layered input", 1, 0);
                return None;
            }
            // RegisterCall forbids projected entry/terminal copies and
            // each compute replaces the whole scope before its diagnostic
            // reads. Enhanced-only outputs never widen these arguments.
            let fields = call.arguments.as_ref()?;
            let mut argument = if let Some(binding) = &self.selector {
                let Some(argument) = binding.bind(input, fields, selected) else {
                    Census::domain("inline selector rejected", 1, 0);
                    return None;
                };
                Census::domain("inline projected child", argument.rows, 0);
                argument
            } else {
                fields.bind(input, selected)
            };
            return BoundBlock::admit(
                block,
                code,
                &mut argument,
                None,
                plan::Ownership::Take,
                None,
            );
        }
        BoundBlock::admit(block, code, input, selected, ownership, None)
    }
}
